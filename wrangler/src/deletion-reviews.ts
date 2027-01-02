/**
 * Member deletions that missed their 72 hours or may have (#3310). The bot's database
 * lists them under random IDs. This copy outlives a database restore, so a person can
 * review each one, and each one is told until Discord is known to have it.
 */

import { OPS_DELETION_REVIEWS_PATH, validActor } from "./ops-control.ts";

/** One page of the bot's list has 500 rows of about 55 bytes. */
export const MAX_REVIEWS_PAGE_BYTES = 64 * 1024;
const PAGE_ROWS = 500;
const IDS_PER_NOTICE = 20;
const NOTICES_PER_TURN = 3;
export const CHANNEL_PAGE = 100;
/** Discord's clock and a slow request may put a notice this far from `tried_at`. */
const SEARCH_MARGIN_MS = 60_000;
const DISCORD_EPOCH_MS = 1_420_070_400_000;
const REVIEW_ID = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;

type State = "missed" | "unknown";
type Listed = [id: string, state: State];
type Row = {
  id: string;
  state: State;
  /** 1 if the database had it at the last read. */
  listed: number;
  /** The last send that Discord did not refuse. It may have the notice from then on. */
  tried_at: number | null;
  /** The channel does not have that notice up to this message ID. */
  searched_to: string | null;
  /** Discord is known to have it. Nobody needs to have read it. */
  told_at: number | null;
  /** A person closed the review. */
  closed_at: number | null;
};
export type Message = { id: string; content: string };
/** "unknown": no answer, or one that does not say whether Discord has the message. */
export type Posted = "sent" | "refused" | "unknown";
export interface Channel {
  post(content: string): Promise<Posted>;
  /** The first messages after this ID, at most `CHANNEL_PAGE`, in any order. Null if nobody can tell. */
  after(id: string): Promise<Message[] | null>;
}

function parsePage(body: string): Listed[] {
  const page: unknown = JSON.parse(body);
  const valid = Array.isArray(page) && page.length <= PAGE_ROWS && page.every((row) =>
    Array.isArray(row) && row.length === 2 && REVIEW_ID.test(row[0]) && (row[1] === "missed" || row[1] === "unknown"));
  if (!valid) throw new Error("invalid_deletion_reviews_page");
  return page as Listed[];
}

export function parseClosing(value: unknown): { id: string; actor: string } | null {
  const { id, actor } = (value ?? {}) as Record<string, unknown>;
  return typeof id === "string" && REVIEW_ID.test(id) && validActor(actor) ? { id, actor } : null;
}

const snowflakeAt = (ms: number) => String(BigInt(Math.max(0, ms - DISCORD_EPOCH_MS)) << 22n);
const timeOf = (snowflake: bigint) => Number(snowflake >> 22n) + DISCORD_EPOCH_MS;

export class DeletionReviews {
  private readonly sql: SqlStorage;

  constructor(sql: SqlStorage) {
    this.sql = sql;
    sql.exec(`CREATE TABLE IF NOT EXISTS deletion_reviews (
      id TEXT PRIMARY KEY NOT NULL,
      state TEXT NOT NULL,
      listed INTEGER NOT NULL,
      tried_at INTEGER,
      searched_to TEXT,
      told_at INTEGER,
      closed_at INTEGER
    )`);
  }

  private rows(where = "TRUE"): Row[] {
    return [...this.sql.exec<Row>(`SELECT * FROM deletion_reviews WHERE ${where} ORDER BY id`)];
  }

  /**
   * Take over the whole list, or nothing if a page of it fails. Returns the new IDs.
   * One that the database no longer has stays until a person closes it.
   */
  async read(page: (path: string) => Promise<string>): Promise<string[]> {
    const list = new Map<string, State>();
    for (let after = "", full = true; full;) {
      const rows = parsePage(await page(`${OPS_DELETION_REVIEWS_PATH}${after && `?after=${after}`}`));
      for (const [id, state] of rows) list.set(id, state);
      full = rows.length === PAGE_ROWS;
      after = rows.at(-1)?.[0] ?? "";
    }
    // No await from here on, so storage keeps all of these writes or none.
    const known = new Map(this.rows().map((row) => [row.id, row]));
    const added: string[] = [];
    for (const [id, state] of list) {
      const row = known.get(id);
      if (!row) added.push(id);
      if (!row?.listed || row.state !== state) {
        this.sql.exec(
          `INSERT INTO deletion_reviews (id, state, listed) VALUES (?, ?, 1)
           ON CONFLICT (id) DO UPDATE SET state = excluded.state, listed = 1`, id, state);
      }
    }
    for (const row of known.values()) {
      if (list.has(row.id)) continue;
      if (row.closed_at !== null) this.sql.exec("DELETE FROM deletion_reviews WHERE id = ?", row.id);
      else if (row.listed) this.sql.exec("UPDATE deletion_reviews SET listed = 0 WHERE id = ?", row.id);
    }
    return added;
  }

  /**
   * Tell the channel about each open review once. A send without a known result is
   * looked up in the channel before it is repeated. While the channel cannot be read,
   * those stay uncertain and the others go on. Returns how many are uncertain.
   */
  async tell(channel: Channel, notice: (ids: string[]) => string, deadline: number): Promise<number> {
    const waiting = this.rows("told_at IS NULL AND closed_at IS NULL");
    const tried = waiting.filter((row) => row.tried_at !== null);
    const send = waiting.filter((row) => row.tried_at === null).map((row) => row.id);
    if (tried.length) {
      const from = tried.map((row) => BigInt(row.searched_to!)).reduce((a, b) => a < b ? a : b);
      const page = await channel.after(String(from));
      // A full page says nothing about what follows it, so the next turn goes on from there.
      const last = page?.length === CHANNEL_PAGE ? page.map((message) => BigInt(message.id)).reduce((a, b) => a > b ? a : b) : null;
      for (const row of page ? tried : []) {
        if (page!.some((message) => message.content.includes(row.id))) this.told([row.id]);
        else if (last === null || row.tried_at! + SEARCH_MARGIN_MS < timeOf(last)) send.push(row.id);
        else if (last > BigInt(row.searched_to!)) this.sql.exec("UPDATE deletion_reviews SET searched_to = ? WHERE id = ?", String(last), row.id);
      }
    }
    for (let i = 0; i < NOTICES_PER_TURN * IDS_PER_NOTICE && i < send.length; i += IDS_PER_NOTICE) {
      if (Date.now() >= deadline) break;
      const ids = send.slice(i, i + IDS_PER_NOTICE);
      const now = Date.now();
      for (const id of ids) {
        this.sql.exec("UPDATE deletion_reviews SET tried_at = ?, searched_to = ? WHERE id = ?", now, snowflakeAt(now - SEARCH_MARGIN_MS), id);
      }
      const posted = await channel.post(notice(ids));
      if (posted === "sent") this.told(ids);
      if (posted === "refused") for (const id of ids) this.sql.exec("UPDATE deletion_reviews SET tried_at = NULL WHERE id = ?", id);
      if (posted !== "sent") break;
    }
    return this.rows("tried_at IS NOT NULL AND told_at IS NULL AND closed_at IS NULL").length;
  }

  private told(ids: string[]): void {
    for (const id of ids) this.sql.exec("UPDATE deletion_reviews SET told_at = ? WHERE id = ?", Date.now(), id);
  }

  /** Every review, open or closed. "sent" says that Discord has the notice, no more. */
  all() {
    return this.rows().map((row) => ({
      id: row.id,
      state: row.state,
      inDatabase: row.listed === 1,
      notice: row.told_at !== null ? "sent" : row.tried_at !== null ? "uncertain" : "none",
      reviewedAt: row.closed_at === null ? null : new Date(row.closed_at).toISOString(),
    }));
  }

  /** False if there is no such review. A repeat keeps the first time. */
  close(id: string): boolean {
    this.sql.exec("UPDATE deletion_reviews SET closed_at = COALESCE(closed_at, ?) WHERE id = ?", Date.now(), id);
    return [...this.sql.exec("SELECT 1 FROM deletion_reviews WHERE id = ?", id)].length > 0;
  }
}
