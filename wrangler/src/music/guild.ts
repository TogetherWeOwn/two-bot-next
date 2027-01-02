import { DurableObject } from "cloudflare:workers";
import type { Awaited, MusicBot } from "./bot.ts";
import type { Catalogue } from "./index.ts";
import { humansPresent } from "./autoplay.ts";
import { cardMessage, MARKER, scrubCard, sendCard, visibleRequesters, type CardResult, type CardUpdate, type Restore } from "./card.ts";
import { boundedBody, claimNonce, playerCommand, PLAY_ROUTE, PLAY_WINDOW_MS, SESSION_ROUTE, SESSION_WINDOW_MS, verifiedNonce } from "./control.ts";
import { control, NEEDS_HISTORY, type Press, type PressResult } from "./interactions.ts";
import { LIVE_REQUEST_TIMEOUT_MS, type LiveHint, nntuneContainerEnv, requestLive } from "./nntune.ts";
import { fetchLyrics, fetchLyricsForDisplay, followLyrics, lyricPage, lyricsEnabled, readPosition, showLyrics, LYRICS_UNAVAILABLE, type Lyrics, type LyricsEnv, type Shown } from "./lyrics.ts";
import { lyricsPanel, PANEL_TEXT_UNITS } from "./panel.ts";
import { listenMetadata, playbackUuid, type PlaybackReport } from "./listen.ts";
import { hasListenBrainzToken, Scrobbler } from "./scrobbler.ts";
import { SNOWFLAKE } from "./discord-ids.ts";
import { notifyOps } from "./ops-alert.ts";
import type { DiscordFollowups, FollowupOutcome } from "./discord-followups.ts";
import { canManageQueue, historyRequest, historySongs } from "./history.ts";
import { channelPermissions, musicRefusal } from "./permissions.ts";
import { permissionUnverified, startRefusal } from "../music-bridge.ts";
import { readBoundedText } from "../stream-read.ts";

export { SNOWFLAKE } from "./discord-ids.ts";

export interface MusicEnv extends LyricsEnv {
  DISCORD_FOLLOWUPS: Service<DiscordFollowups>;
  CATALOGUE: DurableObjectNamespace<Catalogue>;
  MUSIC_SIMILAR_AUTOPLAY?: string;
  LISTENBRAINZ_TOKEN?: string;
  MUSIC_HISTORY?: string;
  MUSIC_DJ_ROLE_ID?: string;
  GUILD_MUSIC: DurableObjectNamespace<GuildMusic>;
  MUSIC_BOT: DurableObjectNamespace<MusicBot>;
  MUSIC_POOL_SIZE?: string;
  MUSIC_SOAK_SECONDS?: string;
  MUSIC_GUILD_ID?: string;
  MUSIC_CONTROL_HMAC?: string;
  TWO_BOT?: Fetcher;
  MUSIC_PLACEHOLDER_IMAGE_URL?: string;
  [token: `MUSIC_BOT_TOKEN_${number}`]: string | undefined;
  [key: `MUSIC_BOT_PUBKEY_${number}`]: string | undefined;
  [app: `MUSIC_BOT_APP_${number}`]: string | undefined;
}

type Slot = { identity: number; epoch: number; channel: string | null; expires: number | null; stopping: number };
export type Lease = { identity: number; epoch: number } | { busy: string[] };
export type Start = Pick<Press, "user" | "until">;
type AutoplayTurn = { identity: number; epoch: number; attempt: string; expires: number };
type Resume = { identity: number; epoch: number; channel: string; state: string; ended: number };
export const RESUME_SETTLE_MS = 3_000;
const RESUME_RETRY_MS = 10_000;
export const RESUME_STALE_MS = 3 * 60_000;
const RESUME_AGAIN_MS = 60_000;
const RESUME_ATTEMPT_MS = 30_000;
const RESTORE_WAIT_MS = 10_000;
const ENQUEUE_RESERVE_MS = 20_000;
export const START_CHECK_MS = 3_000;
export const AUTOPLAY_TURN_MS = 5_000;
const RESERVE = "/internal/autoplay/reserve";
type Card = {
  marker: string; identity: number; epoch: number; channel: string; started: number; begun: number | null; state: "unresolved" | "created" | "failed";
  message: string | null; ended: number; failures: number; cursor: string | null; scan: number | null; alerted: number; proofs: number;
};

/** The last history page an alarm read. `opened` and `closed`: the bot could read history before and after it. */
type HistoryPage = {
  identity: number; channel: string; after: string; cursor: string; messages: Record<string, unknown>[]; opened: boolean; closed: boolean;
};

class CleanupError extends Error {
  readonly retryAfter: number | undefined;
  constructor(reason: string, retryAfter?: number) {
    super(reason);
    this.retryAfter = retryAfter;
  }
}
function fail(reason: string): never {
  throw new CleanupError(reason);
}
const MAX_RETRY_AFTER_S = 24 * 60 * 60;
export function retryAfterMs(header: string | null): number | undefined {
  if (header === null || !/^\d{1,6}(?:\.\d{1,3})?$/.test(header)) return undefined;
  const seconds = Number(header);
  return seconds > 0 && seconds <= MAX_RETRY_AFTER_S ? Math.ceil(seconds * 1000) : undefined;
}
async function rateLimited(label: string, response: Response): Promise<never> {
  await response.body?.cancel();
  throw new CleanupError(`${label}_429`, retryAfterMs(response.headers.get("retry-after")) ?? 0);
}
export const SETTINGS_ROUTE = "/internal/settings/v2";
export const LEGACY_SETTINGS = "/internal/settings";
type AutoplayMode = "off" | "similar" | "radio";
type ActiveAutoplay = Exclude<AutoplayMode, "off">;
const AUTOPLAY_SETTING = { off: 0, radio: 1, similar: 2 } as const;
export type MusicSettings = {
  stay_247: boolean; pause_when_empty: boolean; autoplay_mode: AutoplayMode; accent: "cover" | "off"; small_art: boolean;
};

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;
export const SETTLED_MS = HOUR;
const CLEANUPS_PER_ALARM = 10;
const CARDS_PER_LEASE = 4;
const CARD_RECORDS = 256;
const ADMINISTRATOR = 1n << 3n;
const MANAGE_GUILD = 1n << 5n;
const VIEW_CHANNEL = 1n << 10n;
const READ_MESSAGE_HISTORY = 1n << 16n;
const DISCORD_EPOCH = 1_420_070_400_000n;
const NONCE_TRUST_MS = 2 * MINUTE;
const STOP_CLAIM_MS = 2 * MINUTE;
const STOP_TIMEOUT_MS = 30_000;
export const LEASE_MS = 90_000;
const RECORDING = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const PAGE_SIZE = 5;
/** A player's answer to a start that arrived while a refused one was freeing it. The start can lease a player again. */
export const FREED = "freed";
export const ENDED = "This player has ended.";
export const STALE = "This card is out of date. Use the newest one.";
export const notListening = (channel: string) => `TWO Music is being used in <#${channel}>, please join to use commands.`;
export const UNAVAILABLE = "The player couldn't take that right now. Try again.";
const HISTORY_OFF = "History isn't turned on for this server yet.";
const DJ_ONLY = "Only a DJ, server manager, or sole listener can manage the queue.";
export const NOT_IN_VOICE = "Please join a voice channel first.";
export const notPermitted = (channel: string) => `You don't have permission to use music in <#${channel}>.`;
export const STAFF_ONLY = "Autoplay is a server setting: only server staff can turn it on.";
const BUSY = "Every music player is in use right now.";
const QUEUE_FULL = "The queue is full, so nothing was added. Try again when a song ends.";
export const ENDED_CARD_MS = 10 * 60_000;
const ENDED_PRESS_MS = 25_000;

export function poolSize(env: MusicEnv): number {
  return /^[0-3]$/.test(env.MUSIC_POOL_SIZE ?? "") ? Number(env.MUSIC_POOL_SIZE) : 0;
}

function settingsChange(body: Uint8Array, legacy: boolean): ({ guild_id: string } & Partial<MusicSettings>) | undefined {
  try {
    const text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(body);
    const parsed: unknown = JSON.parse(text);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return;
    const { guild_id, ...change } = parsed as Record<string, unknown>;
    const keys = Object.keys(change);
    const key = keys[0];
    if (typeof guild_id !== "string" || keys.length !== 1 || JSON.stringify({ guild_id, ...change }) !== text) return;
    if (legacy && key === "autoplay" && typeof change.autoplay === "boolean") {
      return { guild_id, autoplay_mode: change.autoplay ? "radio" : "off" };
    }
    if (key === "accent" || (!legacy && (key === "autoplay_mode" || key === "stay_247" || key === "pause_when_empty"))) {
      return { guild_id, ...change };
    }
  } catch { }
}

function snowflakeAt(time: number): string {
  return String((BigInt(Math.max(time, Number(DISCORD_EPOCH))) - DISCORD_EPOCH) << 22n);
}

const scannedTo = (card: Card) => card.cursor ?? snowflakeAt(card.started - MINUTE);

/** Whether `page` holds every message a read from this card's own position would need next. */
function covers(page: HistoryPage, card: Card): boolean {
  const after = BigInt(scannedTo(card));
  return page.identity === card.identity && page.channel === card.channel && BigInt(page.after) <= after
    && (page.messages.length < 100 || after < BigInt(page.cursor)) && (page.opened || card.cursor !== null);
}

const CONTROL = /^twm:([a-z0-9]{20}):(\d{1,20}):(?:previous|play|pause|skip|stop|queue|queue_prev|queue_next|queue_last|queue_first|history|reverse_queue|clear_queue|clear_history|shuffle|loop_off|loop_track|loop_queue|seek_back|seek_forward|browse|settings|restore|autoplay|join)$/;
const MAX_REVISION = 2n ** 64n - 1n;

function carries(value: unknown, marker: string, depth = 8): boolean {
  if (depth === 0) return false;
  if (Array.isArray(value)) return value.some((item) => carries(item, marker, depth - 1));
  if (!value || typeof value !== "object") return false;
  const { type, custom_id: id, components, accessory } = value as Record<string, unknown>;
  const control = type === 2 && typeof id === "string" ? CONTROL.exec(id) : null;
  if (control?.[1] === marker && BigInt(control[2]!) <= MAX_REVISION) return true;
  return carries(components, marker, depth - 1) || carries(accessory, marker, depth - 1);
}

async function discord(token: string, path: string, method = "GET"): Promise<Response> {
  return fetch(`https://discord.com/api/v10${path}`, {
    method, headers: { authorization: `Bot ${token}` }, redirect: "manual", signal: AbortSignal.timeout(10_000),
  });
}

const ERROR_BODY_BYTES = 4 * 1024;
const READ_BYTES = 1024 * 1024;
// One history page is up to 100 messages, each with a reply and mentions: a legitimate page runs to several MiB.
const HISTORY_BYTES = 8 * 1024 * 1024;
const GONE = Symbol("gone");
const UNKNOWN_CHANNEL = 10003;
const UNKNOWN_MESSAGE = 10008;

async function gone(response: Response, ...codes: number[]): Promise<boolean> {
  if (response.status !== 404 || !codes.length) {
    await response.body?.cancel();
    return false;
  }
  try {
    const body = await readBoundedText(response, ERROR_BODY_BYTES);
    if (body === null) return false;
    const { code } = JSON.parse(body) as { code?: unknown };
    return typeof code === "number" && codes.includes(code);
  } catch {
    return false;
  }
}

export function retryDelay(failures: number, sinceEnd: number): number {
  return sinceEnd >= DAY ? DAY : Math.min(MINUTE * 2 ** Math.min(failures, 10), 4 * HOUR);
}

export class GuildMusic extends DurableObject<MusicEnv> {
  protected readonly sql = this.ctx.storage.sql;
  readonly #cardWrites = new Set<string>();
  readonly #endedPresses = new Set<string>();
  readonly #lyricViews = new Set<string>();
  readonly #scrobbler: Scrobbler;
  #historyTail: Promise<unknown> = Promise.resolve();
  #switchWriters = 0;
  /** Start Autoplays still waiting on their player, and the setting to put back if they all fail. A newer choice drops it. */
  readonly #restoring = new Map<string, Promise<void>>();

  constructor(ctx: DurableObjectState, env: MusicEnv) {
    super(ctx, env);
    this.#scrobbler = new Scrobbler(ctx.storage, env, {
      wake: (at) => this.#armAt(at),
      count: (metric, value) => console.warn(metric, value),
    });
    for (const ddl of [
      "CREATE TABLE IF NOT EXISTS slots (identity INTEGER PRIMARY KEY, epoch INTEGER NOT NULL, channel TEXT, expires INTEGER, stopping INTEGER NOT NULL)",
      "CREATE TABLE IF NOT EXISTS meta (id INTEGER PRIMARY KEY, guild TEXT NOT NULL)",
      "CREATE TABLE IF NOT EXISTS history_clear (id INTEGER PRIMARY KEY, cutoff_us INTEGER NOT NULL)",
      "CREATE TABLE IF NOT EXISTS presses (id TEXT PRIMARY KEY, expires INTEGER NOT NULL)", "CREATE INDEX IF NOT EXISTS presses_expires ON presses (expires)",
      `CREATE TABLE IF NOT EXISTS cards (marker TEXT PRIMARY KEY, identity INTEGER NOT NULL, epoch INTEGER NOT NULL,
        channel TEXT NOT NULL, started INTEGER NOT NULL, begun INTEGER, state TEXT NOT NULL, message TEXT, ended INTEGER, due INTEGER,
        failures INTEGER NOT NULL DEFAULT 0, cursor TEXT, scan INTEGER, alerted INTEGER NOT NULL DEFAULT 0, proofs INTEGER NOT NULL DEFAULT 0)`,
      "CREATE TABLE IF NOT EXISTS settings (id INTEGER PRIMARY KEY, autoplay INTEGER NOT NULL, accent TEXT NOT NULL)",
      "INSERT OR IGNORE INTO settings (id, autoplay, accent) VALUES (1, 0, 'cover')",
      "CREATE TABLE IF NOT EXISTS autoplay_turn (id INTEGER PRIMARY KEY, identity INTEGER NOT NULL, epoch INTEGER NOT NULL, attempt TEXT NOT NULL, expires INTEGER NOT NULL)",
      "DROP TABLE IF EXISTS live_plays",
      `CREATE TABLE IF NOT EXISTS resume (identity INTEGER NOT NULL, epoch INTEGER NOT NULL, channel TEXT NOT NULL, state TEXT,
        saved INTEGER NOT NULL, interrupted INTEGER, ended INTEGER, due INTEGER, restored INTEGER, PRIMARY KEY (identity, epoch))`,
    ]) this.sql.exec(ddl);
    if (!this.#rows("SELECT name FROM pragma_table_info('settings') WHERE name = 'revision'").length) {
      this.sql.exec("ALTER TABLE settings ADD COLUMN revision INTEGER NOT NULL DEFAULT 0");
    }
    // `choices` counts what staff chose for autoplay, also the mode it already had, so a pending Start Autoplay never overrides them.
    for (const [column, value] of [["stay_247", 0], ["pause_when_empty", 1], ["small_art", 1], ["choices", 0]] as const) {
      if (!this.#rows("SELECT name FROM pragma_table_info('settings') WHERE name = ?", column).length) {
        this.sql.exec(`ALTER TABLE settings ADD COLUMN ${column} INTEGER NOT NULL DEFAULT ${value}`);
      }
    }
    if (!this.#rows("SELECT name FROM pragma_table_info('resume') WHERE name = 'holds'").length) this.sql.exec("ALTER TABLE resume ADD COLUMN holds TEXT");
    for (const [column, type] of [["begun", "INTEGER"], ["proofs", "INTEGER NOT NULL DEFAULT 0"], ["restore", "TEXT"], ["restoring", "INTEGER NOT NULL DEFAULT 0"]] as const) {
      if (!this.#rows("SELECT name FROM pragma_table_info('cards') WHERE name = ?", column).length) {
        this.sql.exec(`ALTER TABLE cards ADD COLUMN ${column} ${type}`);
      }
    }
    // A Join or Start Autoplay that a restart cut off kept its card beside the new player's. Nothing else retires it then.
    this.sql.exec(`UPDATE cards SET restore = NULL, due = ? WHERE restore IS NOT NULL AND ended IS NOT NULL AND NOT restoring AND EXISTS (
      SELECT 1 FROM cards AS newer WHERE newer.channel = cards.channel AND newer.marker != cards.marker AND newer.message IS NOT NULL
        AND newer.started >= cards.ended)`, Date.now());
  }

  #rows<T>(query: string, ...args: (string | number | null)[]): T[] {
    return this.sql.exec(query, ...args).toArray() as T[];
  }

  #bind(guild: string) {
    if (!SNOWFLAKE.test(guild) || guild !== this.env.MUSIC_GUILD_ID
      || !this.ctx.id.equals(this.env.GUILD_MUSIC.idFromName(guild))) throw RangeError("invalid guild");
    const [bound] = this.#rows<{ guild: string }>("INSERT INTO meta VALUES (1, ?) ON CONFLICT (id) DO UPDATE SET guild = guild RETURNING guild", guild);
    if (bound!.guild !== guild) throw RangeError("guild mismatch");
  }

  #bot(identity: number) {
    const { guild } = this.sql.exec<{ guild: string }>("SELECT guild FROM meta").one();
    return this.env.MUSIC_BOT.getByName(`${guild}:${identity}`);
  }

  #busy(): { busy: string[] } {
    return { busy: this.#rows<{ channel: string }>(
      "SELECT DISTINCT channel FROM slots WHERE channel IS NOT NULL ORDER BY channel",
    ).map((row) => row.channel) };
  }

  /** The slots `lease` tries for `channel`, in order. One that is live there is the only choice. */
  #candidates(channel: string): Slot[] {
    const pool = poolSize(this.env);
    for (let identity = 1; identity <= pool; identity++) this.sql.exec("INSERT OR IGNORE INTO slots VALUES (?, 0, NULL, NULL, 0)", identity);
    const now = Date.now();
    const slots = this.#rows<Slot>("SELECT * FROM slots ORDER BY identity");
    const same = slots.find((slot) => slot.channel === channel);
    if (same && same.expires! > now && same.stopping === 0) return same.identity <= pool ? [same] : [];
    const grantable = slots.filter((slot) => slot.identity <= pool && slot !== same);
    return [...(same ? [same] : []),
      ...grantable.filter((slot) => slot.expires === null && slot.stopping === 0),
      ...grantable.filter((slot) => slot.expires !== null && slot.expires <= now && slot.stopping <= now - STOP_CLAIM_MS),
    ];
  }

  /** After a pool reduction the room's expired slot still needs stopping, but cannot serve the room. */
  #firstPlayer(channel: string): number {
    const pool = poolSize(this.env);
    return this.#candidates(channel).find((slot) => slot.identity <= pool)?.identity ?? 1;
  }

  lease(guild: string, channel: string, start: Start): Promise<Lease | { refused: 403 | 408 | 503 }>;
  lease(guild: string, channel: string): Promise<Lease>;
  async lease(guild: string, channel: string, start?: Start) {
    this.#bind(guild);
    if (!SNOWFLAKE.test(channel)) throw RangeError("invalid channel");
    const pool = poolSize(this.env);
    const now = Date.now();
    for (const slot of this.#candidates(channel)) {
      const same = slot.channel === channel;
      if (same && slot.expires! > now && slot.stopping === 0) return { identity: slot.identity, epoch: slot.epoch };
      // The member can move or lose access during lookup even if the same player is still free.
      const inPool = slot.identity <= pool;
      if (start && inPool) {
        const refused = await this.#startRefusal(slot.identity, channel, { guild, ...start });
        if (refused) return { refused };
        if (start.until <= Date.now()) return { refused: 408 as const };
      }
      // Cleanup may have freed the player during that check.
      if (this.#rows("SELECT identity FROM slots WHERE identity = ? AND epoch = ? AND expires IS NOT NULL", slot.identity, slot.epoch).length) {
        if (!await this.#reap(slot)) {
          if (same) break;
          continue;
        }
        // Stop confirmation can outlast the request or the member's access.
        if (start && inPool) {
          if (start.until <= Date.now()) return { refused: 408 as const };
          const refused = await this.#startRefusal(slot.identity, channel, { guild, ...start });
          if (start.until <= Date.now()) return { refused: 408 as const };
          if (refused) return { refused };
        }
      }
      const held = this.#held(channel, pool);
      if (held) return held;
      if (!inPool) continue;
      const [taken] = this.#rows<Slot>(
        "UPDATE slots SET epoch = epoch + 1, channel = ?, expires = ? WHERE identity = ? AND epoch = ? AND expires IS NULL AND stopping = 0 RETURNING *",
        channel, Date.now() + LEASE_MS, slot.identity, slot.epoch,
      );
      if (taken) {
        await this.#arm();
        return { identity: taken.identity, epoch: taken.epoch };
      }
    }
    await this.#arm();
    return this.#held(channel, pool) ?? this.#busy();
  }

  /** Runs a member's start on the room's player. One that a refused start was just freeing is leased once more. */
  async #onPlayer<T>(guild: string, channel: string, start: Start, run: (player: { identity: number; epoch: number }) => Promise<T | typeof FREED>) {
    for (let again = true; ; again = false) {
      const grant = await this.lease(guild, channel, start);
      if ("refused" in grant || "busy" in grant) return grant;
      const result = await run(grant);
      if (result !== FREED) return { result };
      if (!again) return this.#busy();
    }
  }

  #held(channel: string, pool: number) {
    const [slot] = this.#rows<Slot>("SELECT * FROM slots WHERE channel = ?", channel);
    if (!slot) return;
    return slot.expires! > Date.now() && slot.stopping === 0 && slot.identity <= pool
      ? { identity: slot.identity, epoch: slot.epoch } : this.#busy();
  }

  async reportPlayback(identity: number, epoch: number, report: PlaybackReport): Promise<void> {
    const live = () => this.#rows<Slot>(
      "SELECT identity FROM slots WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires > ? AND identity <= ?",
      identity, epoch, Date.now(), poolSize(this.env),
    ).length === 1;
    if (!live()) return;
    const { history, recording_mbid } = report, guild = this.env.MUSIC_GUILD_ID;
    if (history && guild && this.env.MUSIC_HISTORY === "1") {
      const { requested_at_ms, ...start } = history;
      await this.#historyChange(async () => {
        const cutoff = this.#rows<{ cutoff_us: number }>("SELECT cutoff_us FROM history_clear WHERE id = 1")[0]?.cutoff_us ?? 0;
        if (!live() || start.played_at_us <= cutoff) return;
        const play = { ...start, recording_mbid: recording_mbid.toLowerCase() };
        const response = await historyRequest(this.env, guild, { action: "record", play, requested_at_ms }, AbortSignal.timeout(3_000));
        await response?.body?.cancel();
      }).catch(() => {});
    }
    if (!hasListenBrainzToken(this.env) || !live()) return;
    const metadata = await listenMetadata(this.env, report.recording_mbid);
    if (!metadata || !live()) return;
    if (report.played_ms === undefined) {
      this.ctx.waitUntil(this.#scrobbler.playingNow(metadata.track));
      return;
    }
    const play_uuid = await playbackUuid(identity, epoch, report.play);
    if (!live()) return;
    await this.#scrobbler.record({ play_uuid, startedAt: report.started_at }, metadata.track, metadata.durationMs, report.played_ms);
  }

  async renew(identity: number, epoch: number): Promise<boolean> {
    const now = Date.now();
    const renewed = this.#rows("UPDATE slots SET expires = ? WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires > ? AND identity <= ? RETURNING identity",
      now + LEASE_MS, identity, epoch, now, poolSize(this.env)).length === 1;
    if (renewed) await this.#arm();
    return renewed;
  }

  async release(identity: number, epoch: number): Promise<void> {
    const turn = this.#autoplayTurn();
    if (turn?.identity === identity && turn.epoch === epoch) await this.#waitForTurn(turn);
    this.#ended(identity, epoch);
    await this.#arm();
  }

  #ended(identity: number, epoch: number) {
    const now = Date.now();
    this.sql.exec("UPDATE slots SET channel = NULL, expires = NULL, stopping = 0 WHERE identity = ? AND epoch = ?", identity, epoch);
    // An older player (`holds IS NULL`) takes only the fullest save while another waits, so keep its checkpoint across a quick rollout replacement.
    this.sql.exec(`UPDATE resume SET ended = ?, due = ? WHERE identity = ? AND epoch = ? AND due IS NULL AND state IS NOT NULL AND interrupted = 1
      AND saved > ? AND (coalesce(restored, 0) <= ? OR (holds IS NULL AND EXISTS (
        SELECT 1 FROM resume AS other WHERE other.channel = resume.channel AND other.due IS NOT NULL AND other.ended > ?))) AND identity <= ?`,
      now, now + RESUME_SETTLE_MS, identity, epoch, now - RESUME_STALE_MS, now - RESUME_AGAIN_MS, now - RESUME_STALE_MS, poolSize(this.env));
    // The save that counts now, also an empty one, names the older saves it holds, whose answers may have got lost.
    // One from an older player only took over the start of the one it holds.
    this.sql.exec(`DELETE FROM resume WHERE due IS NOT NULL AND NOT (identity = ? AND epoch = ?) AND json_extract(state, '$.opened_ms') IN (
      SELECT value FROM resume AS last, json_each(coalesce(last.holds, json_array(json_extract(last.state, '$.opened_ms'))))
      WHERE last.identity = ? AND last.epoch = ? AND last.channel = resume.channel AND (last.due IS NOT NULL OR last.state IS NULL AND last.interrupted = 1))`,
      identity, epoch, identity, epoch);
    this.sql.exec("DELETE FROM resume WHERE identity = ? AND epoch = ? AND due IS NULL", identity, epoch);
    this.sql.exec("UPDATE cards SET ended = ?, due = CASE WHEN restore IS NULL THEN ? ELSE ? END WHERE identity = ? AND epoch = ? AND ended IS NULL",
      now, now, now + ENDED_CARD_MS, identity, epoch);
  }

  /** `holds` names the older saves that this one contains, each by its `opened_ms`. */
  async saveResume(identity: number, epoch: number, state: string | null, holds: number[] | null = null): Promise<void> {
    const now = Date.now();
    const [slot] = this.#rows<Slot>("SELECT * FROM slots WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires > ? AND identity <= ?",
      identity, epoch, now, poolSize(this.env));
    if (!slot) return;
    this.sql.exec(`INSERT INTO resume (identity, epoch, channel, state, holds, saved) VALUES (?, ?, ?, ?, ?, ?)
      ON CONFLICT (identity, epoch) DO UPDATE SET state = excluded.state, holds = excluded.holds, saved = excluded.saved WHERE due IS NULL`,
      identity, epoch, slot.channel, state, holds && JSON.stringify(holds), now);
  }

  async interruptResume(identity: number, epoch: number): Promise<void> {
    this.sql.exec("UPDATE resume SET interrupted = 1 WHERE identity = ? AND epoch = ?", identity, epoch);
  }

  async endResume(identity: number, epoch: number): Promise<void> {
    this.sql.exec("DELETE FROM resume WHERE channel = (SELECT channel FROM slots WHERE identity = ? AND epoch = ?)", identity, epoch);
  }

  #cancelResume(channel: string): boolean {
    return this.#rows<{ due: number | null }>("DELETE FROM resume WHERE channel = ? RETURNING due", channel)
      .some((row) => row.due !== null);
  }

  #waiting(channel: string): Resume | undefined {
    return this.#rows<Resume>("SELECT * FROM resume WHERE channel = ? AND due IS NOT NULL ORDER BY ended", channel)[0];
  }

  /** The queues still to come back to the channel. The player keeps their places free a minute longer than
   * a save can wait, because a restore may have started just before that. */
  #awaited(channel: string): Awaited | undefined {
    const waiting = this.#rows<{ opened: number; songs: number; ended: number }>(`SELECT ended, json_extract(state, '$.opened_ms') AS opened,
      (json_extract(state, '$.queue.current') IS NOT NULL) + json_array_length(state, '$.queue.upcoming') AS songs
      FROM resume WHERE channel = ? AND due IS NOT NULL AND opened AND songs ORDER BY ended`, channel);
    const last = waiting.at(-1);
    return last && { saves: waiting.map(({ opened, songs }) => [opened, songs]),
      ms: Math.max(0, last.ended + RESUME_STALE_MS - Date.now()) + MINUTE };
  }

  async #restoreFirst(channel: string, until: number) {
    const waiting = this.#waiting(channel);
    if (!waiting || until <= Date.now()) return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    await Promise.race([this.#restore(waiting), new Promise((resolve) => { timer = setTimeout(resolve, until - Date.now()); })]);
    clearTimeout(timer);
  }

  async #restoreDue(now: number) {
    this.sql.exec("DELETE FROM resume WHERE (due IS NULL AND saved <= ?) OR ended <= ?", now - RESUME_STALE_MS, now - RESUME_STALE_MS);
    for (const row of this.#rows<Resume>("SELECT * FROM resume WHERE due <= ?", now)) await this.#restore(row);
  }

  #restore(row: Resume): Promise<void> {
    const id = `${row.identity}:${row.epoch}`;
    let attempt = this.#restoring.get(id);
    if (!attempt) {
      this.sql.exec("UPDATE resume SET due = ? WHERE identity = ? AND epoch = ?", Date.now() + RESUME_RETRY_MS, row.identity, row.epoch);
      attempt = this.#tryRestore(row).catch(() => {}).finally(() => this.#restoring.delete(id));
      this.#restoring.set(id, attempt);
    }
    return attempt;
  }

  async #tryRestore(row: Resume): Promise<void> {
    const { identity, epoch, channel, state, ended } = row;
    const guild = this.env.MUSIC_GUILD_ID!;
    const forget = () => this.sql.exec("DELETE FROM resume WHERE identity = ? AND epoch = ?", identity, epoch);
    const waiting = () => this.#rows("SELECT identity FROM resume WHERE identity = ? AND epoch = ?", identity, epoch).length === 1;
    if (!poolSize(this.env)) return void forget();
    const presence = await humansPresent(this.env, guild, channel);
    if (presence === "empty") return void forget();
    if (presence !== "occupied" || !waiting()) return;
    const grant = await this.lease(guild, channel);
    if ("busy" in grant) return;
    const next = await this.#nextRestore(row, grant);
    if (!next) return;
    if (next.identity !== identity || next.epoch !== epoch) return this.#restore(next);
    const status = waiting()
      ? await this.#bot(grant.identity).restore({ guild, channel, ...grant }, state, Date.now() + RESUME_ATTEMPT_MS) : 409;
    // Once the player ended, its last save decides what came back. An answer after that decides nothing.
    if (!this.#rows("SELECT identity FROM slots WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires > ?",
      grant.identity, grant.epoch, Date.now()).length) return;
    if (!waiting() || status === 410) {
      forget();
      if (await this.#bot(grant.identity).stopAndConfirm(grant.epoch)) await this.release(grant.identity, grant.epoch);
      return;
    }
    if (status === 400 || status === 404) {
      forget();
      // 404 is an image from before restores.
      console.warn(JSON.stringify({ event: "music_restore_refused", reason: status === 400 ? "malformed" : "unsupported" }));
      return;
    }
    if (status !== 204) return;
    forget();
    const now = Date.now();
    this.sql.exec(`INSERT INTO resume (identity, epoch, channel, saved, restored) VALUES (?, ?, ?, ?, ?)
      ON CONFLICT (identity, epoch) DO UPDATE SET restored = excluded.restored`, grant.identity, grant.epoch, channel, now, now);
    // While another save waits, a member can still ask for it on its card.
    await this.#retireEndedCard(channel, this.#waiting(channel) && { identity, epoch });
    console.log(JSON.stringify({ event: "music_session_restored", after_ms: now - ended }));
  }

  /** The saved queue to send first. A player that takes only one gets the one with the most songs, and none after that:
   * the others wait for the next player. */
  async #nextRestore(row: Resume, player: { identity: number; epoch: number }): Promise<Resume | undefined> {
    const waiting = this.#rows<Resume & { opened: number }>(`SELECT *, json_extract(state, '$.opened_ms') AS opened FROM resume
      WHERE channel = ? AND due IS NOT NULL ORDER BY json_array_length(state, '$.queue.upcoming') DESC, ended`, row.channel);
    const took = this.#rows("SELECT 1 FROM resume WHERE identity = ? AND epoch = ? AND restored IS NOT NULL", player.identity, player.epoch).length > 0;
    if (waiting.length < 2 && !took) return row;
    const told = await this.#bot(player.identity).restored({ guild: this.env.MUSIC_GUILD_ID!, channel: row.channel, ...player }, Date.now() + RESUME_ATTEMPT_MS);
    if (!told || told.restored) return told && row;
    return waiting.find(({ opened }) => opened === told.opened_ms) ?? (took ? undefined : waiting[0]);
  }

  /** A card whose restore has begun (`restoring`) keeps the songs still missing until they are queued or its ten minutes are up.
   * One whose button is being handled keeps them until that ends. */
  async #retireEndedCard(channel: string, of?: { identity: number; epoch: number }) {
    if (this.#rows(`UPDATE cards SET restore = NULL, due = ? WHERE channel = ? AND restore IS NOT NULL AND ended IS NOT NULL AND NOT restoring
      AND identity = coalesce(?, identity) AND epoch = coalesce(?, epoch) AND marker NOT IN (SELECT value FROM json_each(?)) RETURNING marker`,
      Date.now(), channel, of?.identity ?? null, of?.epoch ?? null, JSON.stringify([...this.#endedPresses])).length) await this.#arm();
  }

  async cardBegin(identity: number, epoch: number, marker: string): Promise<boolean> {
    if (!MARKER.test(marker)) throw RangeError("invalid marker");
    const now = Date.now();
    const [slot] = this.#rows<Slot>("SELECT * FROM slots WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires > ? AND identity <= ?",
      identity, epoch, now, poolSize(this.env));
    if (!slot) return false;
    const { lease, total } = this.sql.exec<{ lease: number; total: number }>(
      "SELECT count(*) FILTER (WHERE identity = ? AND epoch = ?) AS lease, count(*) AS total FROM cards WHERE marker != ?", identity, epoch, marker).one();
    if (lease >= CARDS_PER_LEASE || total >= CARD_RECORDS) return false;
    await this.#retireEndedCard(slot.channel!);
    this.sql.exec(`INSERT INTO cards (marker, identity, epoch, channel, started, begun, state) VALUES (?, ?, ?, ?, ?, ?, 'unresolved')
      ON CONFLICT (marker) DO UPDATE SET begun = excluded.begun
      WHERE identity = excluded.identity AND epoch = excluded.epoch AND state = 'unresolved' AND ended IS NULL`,
      marker, identity, epoch, slot.channel, now, now);
    return this.#rows("SELECT marker FROM cards WHERE marker = ? AND identity = ? AND epoch = ? AND state = 'unresolved' AND ended IS NULL",
      marker, identity, epoch).length === 1;
  }

  async cardSettled(identity: number, epoch: number, marker: string, message: string | null): Promise<void> {
    if (message !== null && !SNOWFLAKE.test(message)) throw RangeError("invalid message");
    this.sql.exec("UPDATE cards SET state = ?, message = ? WHERE marker = ? AND identity = ? AND epoch = ? AND state = 'unresolved' AND ended IS NULL",
      message === null ? "failed" : "created", message, marker, identity, epoch);
  }

  async publishCard(identity: number, epoch: number, update: CardUpdate): Promise<CardResult> {
    const { marker, body, fallback } = update;
    const token = this.env[`MUSIC_BOT_TOKEN_${identity}`];
    // These Discord bot accounts share their user ID with the owning application.
    const bot = this.env[`MUSIC_BOT_APP_${identity}`];
    const lease = () => this.#rows<{ channel: string; message: string | null; started: number | null }>(
      `SELECT slots.channel, cards.message, cards.started FROM slots LEFT JOIN cards
        ON cards.marker = ? AND cards.identity = slots.identity AND cards.epoch = slots.epoch AND cards.ended IS NULL
        WHERE slots.identity = ? AND slots.epoch = ? AND slots.expires > ? AND slots.stopping = 0 AND slots.identity <= ?`,
      marker, identity, epoch, Date.now(), poolSize(this.env))[0];
    const target = lease();
    if (!token || !bot || !target) return { status: 409 };
    if (!MARKER.test(marker) || !carries(body.components, marker) || (fallback && !carries(fallback.components, marker))) {
      return { status: 400 };
    }
    if (this.#cardWrites.has(marker)) return { status: 429, after: "1" };
    const { channel, message, started } = target;
    const beforeCutoff = () => started === null || Date.now() - started < NONCE_TRUST_MS;
    this.#cardWrites.add(marker);
    try {
      if (!message && (!update.create || !beforeCutoff() || !await this.cardBegin(identity, epoch, marker))) {
        return { status: 409 };
      }
      const live = () => !!lease() && (!!message || beforeCutoff());
      await scrubCard(this.env, this.env.MUSIC_GUILD_ID!, update);
      if (!live()) return { status: 409 };
      const response = await sendCard(token, channel, message, update, live);
      if (message && response.ok && update.restore) {
        this.sql.exec("UPDATE cards SET restore = ? WHERE marker = ? AND identity = ? AND epoch = ?",
          JSON.stringify(update.restore), marker, identity, epoch);
      }
      if (message || !response.ok) {
        await response.body?.cancel();
        const after = response.status === 429 ? response.headers.get("retry-after") : null;
        return { status: response.ok ? 204 : response.status, ...(after ? { after } : {}) };
      }
      const created = await cardMessage(response, channel, bot);
      if (!created || !carries(created.components, marker)) return { status: 502 };
      if (started === null) {
        await this.cardSettled(identity, epoch, marker, created.id);
      } else {
        this.sql.exec("UPDATE cards SET message = ? WHERE marker = ? AND identity = ? AND epoch = ? AND ended IS NULL",
          created.id, marker, identity, epoch);
      }
      // A failed press may have put the songs back while the POST was in flight.
      if (lease()?.message) await this.#retireEndedCard(channel);
      return { status: 204 };
    } catch {
      return { status: 502 };
    } finally {
      this.#cardWrites.delete(marker);
    }
  }

  async press(press: Press): Promise<PressResult> {
    const now = Date.now();
    if (!this.#claimPress(press, now)) return null;
    const button = control(press.customId);
    const marker = button?.marker, message = press.message;
    const onCard = (shown: string | null) => button?.action === "seek_back" || button?.action === "seek_forward" ? shown !== null : shown === message;
    if (!button || !marker) return ENDED;
    if (button.action === "restore" || button.action === "autoplay" || button.action === "join") {
      return this.#endedPress(press, marker, button.action);
    }
    if ((button.action === "history" || button.action === "clear_history") && this.env.MUSIC_HISTORY !== "1") return HISTORY_OFF;
    const live = (epoch?: number) => this.#rows<Slot & { card_message: string | null }>(
      `SELECT slots.*, cards.message AS card_message FROM slots
       LEFT JOIN cards ON cards.identity = slots.identity AND cards.epoch = slots.epoch AND cards.marker = ? AND cards.ended IS NULL
       WHERE slots.identity = ? AND slots.channel = ? AND slots.expires > ? AND slots.stopping = 0
         AND slots.identity <= ? AND slots.epoch = coalesce(?, slots.epoch)`,
      marker, press.identity, press.channel, Date.now(), poolSize(this.env), epoch ?? null)[0];
    const slot = live();
    const token = this.env[`MUSIC_BOT_TOKEN_${press.identity}`];
    if (!slot) return ENDED;
    if (!onCard(slot.card_message)) return STALE;
    const isLiveCard = (epoch: number) => live(epoch)?.card_message === message;
    if (!token) return UNAVAILABLE;
    const voice = await this.#voiceChannel(token, press, now);
    if (voice === undefined) return UNAVAILABLE;
    if (voice !== slot.channel) return notListening(press.channel);
    const current = live(slot.epoch);
    if (!current) return ENDED;
    if (!onCard(current.card_message)) return STALE;
    const { action } = button, { guild, channel, identity, user } = press, { epoch } = slot;
    const managing = action === "reverse_queue" || action === "clear_queue" || action === "clear_history";
    const history = () => this.#openHistory(press, epoch, current.expires!, isLiveCard);
    if (action === "history") return history();
    if (action === "play" || action === "previous") {
      const refused = await musicRefusal(token, guild, channel, user, AbortSignal.timeout(START_CHECK_MS));
      if (refused) return refused === 403 ? notPermitted(channel) : UNAVAILABLE;
    }
    if (!managing) {
      const result = await this.#bot(identity).press(epoch, press, Math.min(press.until, current.expires!));
      return result !== NEEDS_HISTORY ? result : this.env.MUSIC_HISTORY === "1" ? history() : null;
    }
    const expires = Math.min(press.until, current.expires!, Date.now() + 8_000);
    const remaining = expires - Date.now();
    if (remaining <= 0) return ENDED;
    const signal = AbortSignal.timeout(remaining);
    const mutate = async () => {
      if (!await canManageQueue(this.env, press, signal)) return DJ_ONLY;
      if (signal.aborted || !isLiveCard(epoch)) return ENDED;
      const cutoff = Date.now() * 1_000;
      const response = action === "clear_history" ? await historyRequest(this.env, guild, { action: "clear" }, signal)
        : await this.#bot(identity).command({ guild, channel, identity, epoch }, user, { action }, expires);
      await response?.body?.cancel();
      if (response?.status !== 204) return UNAVAILABLE;
      if (action !== "clear_history") return null;
      this.sql.exec("INSERT OR REPLACE INTO history_clear VALUES (1, ?)", cutoff);
      await this.#bot(identity).press(epoch, press, expires);
      return null;
    };
    return action === "clear_history" ? this.#historyChange(mutate) : mutate();
  }

  async #openHistory(press: Press, epoch: number, leaseEnds: number, isLiveCard: (epoch: number) => boolean): Promise<PressResult> {
    const expires = Math.min(press.until, leaseEnds, Date.now() + 8_000);
    if (expires <= Date.now()) return ENDED;
    const songs = await historySongs(this.env, press.guild, AbortSignal.timeout(expires - Date.now()));
    if (!isLiveCard(epoch)) return ENDED;
    return songs ? this.#bot(press.identity).press(epoch, press, expires, songs) : UNAVAILABLE;
  }

  async #voiceChannel(token: string, press: Pick<Press, "guild" | "user" | "until">, now: number): Promise<string | null | undefined> {
    const signal = AbortSignal.timeout(Math.min(10_000, press.until - now));
    const response = await fetch(`https://discord.com/api/v10/guilds/${press.guild}/voice-states/${press.user}`, {
      headers: { authorization: `Bot ${token}` }, redirect: "manual", signal,
    });
    if (response.status !== 200) return (await response.body?.cancel(), response.status === 404 ? null : undefined);
    const bytes = await boundedBody(response, 4096, signal);
    if (!bytes) return;
    const state = JSON.parse(new TextDecoder().decode(bytes));
    return state?.user_id === press.user && typeof state.channel_id === "string" && SNOWFLAKE.test(state.channel_id) ? state.channel_id : null;
  }

  async #endedPress(press: Press, marker: string, action: "restore" | "autoplay" | "join"): Promise<PressResult> {
    const kept = () => this.#rows<{ restore: string; restoring: number; ended: number }>(
      `SELECT restore, restoring, ended FROM cards WHERE marker = ? AND identity = ? AND channel = ? AND message = ?
        AND ended IS NOT NULL AND restore IS NOT NULL`, marker, press.identity, press.channel, press.message)[0];
    const original = kept();
    const expired = () => !original || Date.now() >= original.ended + ENDED_CARD_MS;
    const token = this.env[`MUSIC_BOT_TOKEN_${press.identity}`];
    if (expired()) return ENDED;
    if (!token || !poolSize(this.env) || !nntuneContainerEnv(this.env).NNTUNE_API_KEY) return UNAVAILABLE;
    // Staff can choose even the same mode again during the first Discord read.
    const choices = action === "autoplay" ? this.#autoplaySetting().choices : undefined;
    const now = Date.now();
    const channel = await this.#voiceChannel(token, press, now);
    if (channel === undefined) return UNAVAILABLE;
    if (channel === null) return NOT_IN_VOICE;
    if (expired()) return ENDED;
    if (this.#poolFull(poolSize(this.env), channel)) return BUSY;
    // The card owner found the member's room. Only its serving player can confirm access there.
    const refused = await this.#startRefusal(this.#firstPlayer(channel), channel, press, press.identity);
    if (refused) return refused === 403 ? notPermitted(channel) : UNAVAILABLE;
    if (action === "autoplay" && !(BigInt(press.permissions) & (ADMINISTRATOR | MANAGE_GUILD))) return STAFF_ONLY;
    const recovering = action === "restore" && this.#waiting(channel);
    if (recovering) await this.#restoreFirst(channel, Math.min(press.until, now + RESTORE_WAIT_MS));
    if (expired()) return ENDED;
    const card = kept();
    if (recovering && (!card || this.#waiting(channel))) return { message: `Bringing the queue back in <#${channel}>.` };
    if (!card || this.#endedPresses.has(marker)) return ENDED;
    this.#endedPresses.add(marker);
    if (action === "restore") this.sql.exec("UPDATE cards SET restoring = 1 WHERE marker = ?", marker);
    const songs = JSON.parse(card.restore) as Restore;
    let done: string | undefined;
    let refusal = UNAVAILABLE;
    try {
      await this.#restoreFirst(channel, Math.min(press.until, Date.now() + RESTORE_WAIT_MS));
      const answer = await this.#onPlayer(press.guild, channel, { user: press.user, until: press.until }, async (player) => {
        const room = { guild: press.guild, channel, ...player }, expires = Date.now() + ENDED_PRESS_MS;
        const bot = this.#bot(player.identity);
        if (action !== "restore") {
          const joined = await bot.join(room, press.user, expires, choices);
          if (joined === FREED) return FREED;
          if (joined === 204) {
            // The player's object did this already, unless it still runs the version before it.
            if (choices !== undefined) await this.startAutoplay(press.guild, choices).catch(() => {});
            done = this.#autoplaySetting().autoplay !== AUTOPLAY_SETTING.radio || action === "join" ? `Joined <#${channel}>. Add a song with \`/music play\`.`
              : `Autoplay is on: playing members' favorites in <#${channel}>.`;
          }
          return;
        }
        let added = 0;
        while (songs[0]) {
          const result = await bot.enqueue(room, press.user, ...songs[0], expires, false, undefined, undefined, this.#awaited(channel));
          if (result === FREED && !added) return FREED;
          if (result === 204) done = `Restored ${++added === 1 ? "1 song" : `${added} songs`} in <#${channel}>.`;
          else if (result !== "already_queued") {
            if (result === "queue_full") refusal = QUEUE_FULL;
            break;
          }
          songs.shift();
          this.sql.exec("UPDATE cards SET restore = ? WHERE marker = ?", JSON.stringify(songs), marker);
        }
        if (!songs.length) done ??= `Those songs are already queued in <#${channel}>.`;
      });
      if ("refused" in answer) refusal = answer.refused === 403 ? notPermitted(channel) : UNAVAILABLE;
      else if ("busy" in answer) refusal = BUSY;
    } catch { }
    this.#endedPresses.delete(marker);
    // Once Restore has begun, neither another button nor a replacement card consumes its remaining songs.
    const used = action === "restore" ? !songs.length : !card.restoring && (done
      || this.#rows("SELECT marker FROM cards WHERE channel = ? AND ended IS NULL AND message IS NOT NULL", press.channel).length);
    if (used) this.sql.exec("UPDATE cards SET restore = NULL, due = ? WHERE marker = ?", Date.now(), marker);
    else if (action === "restore" && done) done += ` Press Restore Queue again for the ${songs.length === 1 ? "last one" : `other ${songs.length}`}.`;
    await this.#arm();
    return done ? { message: done } : refusal;
  }

  #historyChange<T>(run: () => Promise<T>): Promise<T> {
    const change = this.#historyTail.then(run);
    this.#historyTail = change.catch(() => {});
    return change;
  }

  #claimPress(press: Pick<Press, "id" | "until" | "guild">, now = Date.now()): boolean {
    this.#bind(press.guild);
    this.sql.exec("DELETE FROM presses WHERE expires <= ?", now);
    return now < press.until && this.#rows("INSERT INTO presses VALUES (?, ?) ON CONFLICT DO NOTHING RETURNING id", press.id, press.until).length === 1;
  }

  async lyricView(press: Press, token: string, requestId?: string): Promise<FollowupOutcome | undefined> {
    const { guild, identity, channel, user, message } = press;
    const app = this.env[`MUSIC_BOT_APP_${identity}`];
    if (!app || !lyricsEnabled(this.env) || !this.#claimPress(press)) return;
    const marker = press.customId.split(":")[1] ?? "";
    const [slot] = this.#rows<Slot>(`SELECT slots.* FROM slots JOIN cards USING (identity, epoch, channel)
      WHERE identity = ? AND channel = ? AND marker = ? AND message = ? AND ended IS NULL
      AND expires > ? AND stopping = 0 AND identity <= ?`, identity, channel, marker, message, Date.now(), poolSize(this.env));
    const key = `${identity}:${user}`;
    let settleInitial: (outcome: FollowupOutcome | undefined) => void = () => {};
    const first = new Promise<FollowupOutcome | undefined>((resolve) => { settleInitial = resolve; });
    const edit = async (view: string | Shown, initial: boolean) => {
      const text = typeof view === "string" ? view : "";
      const panel = typeof view === "string" ? undefined : lyricsPanel(this.env, identity, press.customId, press.look ?? {}, view.parts, view.seek);
      if (!initial) return this.env.DISCORD_FOLLOWUPS.editLyrics(app, token, text, false, panel);
      try {
        const outcome = await this.env.DISCORD_FOLLOWUPS.editLyricsOutcome(app, token, text, panel);
        settleInitial(outcome);
        return outcome === "success";
      } catch {
        settleInitial("rpc_failure");
        throw new Error("lyrics follow-up RPC failed");
      }
    };
    const refusal = (text: string) => requestId ? `${text}\n-# Ref: ${requestId}` : text;
    const fallback = () => edit(refusal(LYRICS_UNAVAILABLE), true).catch(() => false);
    if (!slot || this.#lyricViews.has(key) || this.#lyricViews.size >= 8) {
      await edit(refusal(slot ? LYRICS_UNAVAILABLE : ENDED), true).catch(fallback);
      return first;
    }
    this.#lyricViews.add(key);
    this.ctx.waitUntil((async () => {
      const bot = this.#bot(identity);
      const room = { guild, identity, channel, epoch: slot.epoch };
      const response = await bot.command(room, user, { action: "status" }, Math.min(slot.expires!, Date.now() + 5_000));
      const position = await readPosition(response), load = (track: string) => fetchLyricsForDisplay(this.env, track);
      const limit = PANEL_TEXT_UNITS - (press.look?.header?.length ?? 0) - 32;
      const unavailable = refusal(LYRICS_UNAVAILABLE);
      if (!press.customId.endsWith(":synced_lyrics")) return void await showLyrics(position, load, edit, limit, unavailable);
      await followLyrics(position, load, async () => {
        const [live] = this.#rows<Slot>("SELECT * FROM slots WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires > ? AND identity <= ?",
          identity, room.epoch, Date.now(), poolSize(this.env));
        return live ? readPosition(await bot.lyricPosition(room, Math.min(live.expires!, Date.now() + 2_500))) : null;
      }, edit, press.until + 9 * MINUTE, limit, undefined, unavailable); // End one minute before Discord's 15-minute token expiry.
    })().catch(fallback).finally(() => {
      settleInitial(undefined);
      this.#lyricViews.delete(key);
    }));
    return first;
  }

  async #startRefusal(identity: number, channel: string, member: Pick<Press, "guild" | "user" | "until">,
    voiceReadBy?: number): Promise<403 | 503 | undefined> {
    const token = this.env[`MUSIC_BOT_TOKEN_${identity}`];
    if (!token) return 503;
    if (voiceReadBy !== identity) {
      const voice = await this.#voiceChannel(token, member, Date.now()).catch(() => undefined);
      if (voice === undefined) return 503;
      if (voice !== channel) return 403;
    }
    return musicRefusal(token, member.guild, channel, member.user, AbortSignal.timeout(START_CHECK_MS));
  }

  #poolFull(pool: number, channel: string): boolean {
    const { occupied } = this.sql.exec<{ occupied: number }>(
      `SELECT count(*) AS occupied FROM slots WHERE identity <= ? AND channel IS NOT NULL
         AND expires > ? AND stopping = 0 AND NOT EXISTS (SELECT 1 FROM slots WHERE channel = ?)`,
      pool, Date.now(), channel).one();
    return occupied === pool;
  }

  async #play(body: Uint8Array): Promise<Response> {
    const headers = { "cache-control": "no-store" };
    const reply = (status: number) => new Response(null, { status, headers });
    let data;
    try { data = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(body)); }
    catch { return reply(400); }
    const { guild_id: guild, channel_id: channel, member_id: member, recording_mbid: recording, expires_at_ms: expires,
      play_next = false, live = false, live_limit: _retiredLimit, requested_at_ms, ...extra } = data ?? {};
    if (typeof guild !== "string" || guild !== this.env.MUSIC_GUILD_ID || !SNOWFLAKE.test(guild)
      || typeof channel !== "string" || !SNOWFLAKE.test(channel) || typeof member !== "string" || !SNOWFLAKE.test(member)
      || typeof recording !== "string" || !RECORDING.test(recording)
      || typeof play_next !== "boolean" || typeof live !== "boolean" || Object.keys(extra).length
      || (requested_at_ms !== undefined && (!Number.isSafeInteger(requested_at_ms) || requested_at_ms < Number(DISCORD_EPOCH)
        || requested_at_ms > Date.now() + 5_000))
      || !Number.isSafeInteger(expires) || expires > Date.now() + PLAY_WINDOW_MS) return reply(400);
    if (expires <= Date.now()) return reply(408);
    const pool = poolSize(this.env);
    if (!pool || !nntuneContainerEnv(this.env).NNTUNE_API_KEY) return reply(503);
    try {
      // Refuse before a player, a saved queue or a live request is spent. MusicBot asks again once the player is up.
      const playing = this.#rows("SELECT identity FROM slots WHERE channel = ?", channel).length > 0;
      const start = { user: member, until: expires };
      if (live || !playing || this.#waiting(channel)) {
        const refused = await this.#startRefusal(this.#firstPlayer(channel), channel, { guild, ...start });
        // A full pool has no serving player. Its fallback reader may lack access to this room.
        if (refused === 503 && this.#poolFull(pool, channel)) return Response.json({ kind: "pool_busy" }, { headers });
        if (refused) return startRefusal(refused);
      }
      let duration: number | undefined;
      let fetching: LiveHint | undefined;
      if (live) {
        if (this.#poolFull(pool, channel)) return Response.json({ kind: "pool_busy" }, { headers });
        const answer = await requestLive(this.env, recording, Math.min(LIVE_REQUEST_TIMEOUT_MS, expires - Date.now()));
        if (!("track" in answer)) {
          if (answer.status === "unavailable") return reply(503);
          return Response.json({ kind: answer.status === "plan_limit" ? "request_limit" : "not_available" }, { headers });
        }
        const { duration_ms, ...hint } = answer.track;
        duration = duration_ms ?? (await listenMetadata(this.env, recording))?.durationMs;
        if (answer.status === "live") fetching = hint;
      } else {
        duration = (await listenMetadata(this.env, recording))?.durationMs;
      }
      if (duration === undefined || !Number.isSafeInteger(duration) || duration <= 0 || duration > 20 * MINUTE) return reply(422);
      // A save can become due or access can change during the metadata lookup.
      if (this.#waiting(channel)) {
        const refused = await this.#startRefusal(this.#firstPlayer(channel), channel, { guild, ...start });
        if (refused) return startRefusal(refused);
      }
      await this.#restoreFirst(channel, expires - ENQUEUE_RESERVE_MS);
      if (expires <= Date.now()) return reply(408);
      const length = duration;
      const answer = await this.#onPlayer(guild, channel, start, async ({ identity, epoch }) => {
        const [slot] = this.#rows<Slot>("SELECT * FROM slots WHERE identity = ? AND channel = ? AND epoch = ? AND expires > ? AND stopping = 0",
          identity, channel, epoch, Date.now());
        return slot ? this.#bot(identity).enqueue({ guild, channel, identity, epoch }, member, recording, length,
          Math.min(expires, slot.expires!), play_next, requested_at_ms, fetching, this.#awaited(channel)) : 409;
      });
      if ("refused" in answer) return answer.refused === 408 ? reply(408) : startRefusal(answer.refused);
      if ("busy" in answer) {
        if (this.#poolFull(pool, channel) && expires > Date.now()) return Response.json({ kind: "pool_busy" }, { headers });
        return reply(409);
      }
      const { result } = answer;
      if (result === 204 && fetching) return Response.json({ kind: "live_started" }, { headers });
      if (result === "permission_unverified") return startRefusal(503);
      return typeof result === "string" ? Response.json({ kind: result }, { headers }) : reply(result);
    } catch { return reply(503); }
  }

  async #command(body: Uint8Array): Promise<Response> {
    const headers = { "cache-control": "no-store" };
    const reject = (status: number) => new Response(null, { status, headers });
    const show = (lyrics: Lyrics, requested: number) => {
      const { kind, description, page, pages } = lyricPage(lyrics, requested);
      return Response.json({ kind, description: pages > 1 ? `**Page ${page} of ${pages}**\n${description}` : description }, { headers });
    };
    let data;
    try { data = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(body)); }
    catch { return reject(400); }
    try {
      const { guild_id: guild, channel_id: channel, member_id: member, action, page, expires_at_ms: expires, ...extra } =
        data ?? {};
      const lyrics = action === "lyrics";
      const read = lyrics || action === "np" || action === "queue" || action === "timestamp";
      if (lyrics && !lyricsEnabled(this.env)) return reject(404);
      const command = read && !Object.keys(extra).length ? { action: "status" as const } : playerCommand(action, extra);
      if (typeof guild !== "string" || typeof channel !== "string" || !SNOWFLAKE.test(channel)
        || typeof member !== "string" || !SNOWFLAKE.test(member) || !command
        || (action === "queue" || lyrics ? !Number.isSafeInteger(page) || page < 1 || page > 100 : page !== undefined)
        || !Number.isSafeInteger(expires) || expires > Date.now() + SESSION_WINDOW_MS
        || command.action === "remove_mine" && command.invoked_at_ms >= expires) return reject(400);
      if (expires <= Date.now()) return reject(408);
      this.#bind(guild);
      const cancelled = command.action === "stop" && this.#cancelResume(channel);
      const [slot] = this.#rows<Slot>("SELECT * FROM slots WHERE channel = ?", channel);
      if (cancelled && !slot) return reject(204);
      if (!slot && action === "timestamp") return Response.json({ kind: "timestamp", time: null }, { headers });
      if (!slot) return lyrics ? show({ kind: "none" }, page)
        : read ? this.#sessionReply(action, page, null, [], expires) : reject(404);
      if (slot.expires! <= Date.now() || slot.stopping !== 0 || slot.identity > poolSize(this.env)) return reject(409);
      const { identity, epoch } = slot;
      const until = Math.min(expires, slot.expires!);
      const response = await this.#bot(identity).command({ guild, channel, epoch, identity }, member, command, until);
      if (lyrics) {
        const position = await readPosition(response);
        const result = position ? await fetchLyrics(this.env, position.track) : { kind: "none" } as const;
        return Date.now() < until ? show(result, page) : reject(408);
      }
      if (read && response.status === 200) {
        const remaining = until - Date.now();
        const bytes = remaining > 0 ? await boundedBody(response, 8192, AbortSignal.timeout(remaining)) : undefined;
        if (!bytes) return reject(503);
        const { current, upcoming, requesters, opened_ms, position_ms, duration_ms } = JSON.parse(new TextDecoder().decode(bytes));
        const isRecording = (value: unknown) => typeof value === "string" && RECORDING.test(value);
        if ((current !== null && !isRecording(current)) || !Array.isArray(upcoming) || upcoming.length > 100 || !upcoming.every(isRecording)) return reject(503);
        if (action === "timestamp") {
          if (Date.now() >= until) return reject(408);
          if (current === null) return Response.json({ kind: "timestamp", time: null }, { headers });
          if (!Number.isSafeInteger(position_ms) || position_ms < 0 || !Number.isSafeInteger(duration_ms)
            || duration_ms < 1 || duration_ms > 20 * MINUTE || position_ms > duration_ms) return reject(503);
          return Response.json({ kind: "timestamp", time: { position_ms, duration_ms } }, { headers });
        }
        const ids = Array.isArray(requesters) && requesters.length === upcoming.length
          && requesters.every((id) => id === null || (typeof id === "string" && SNOWFLAKE.test(id))) ? requesters : [];
        return this.#sessionReply(action, page, current, upcoming, until, guild, opened_ms, ids);
      }
      void response.body?.cancel().catch(() => {});
      if (cancelled && response.status === 409) return reject(204);
      if (permissionUnverified(response)) return startRefusal(503);
      return reject((response.status === 204 && !read) || [403, 408, 409, 410].includes(response.status) ? response.status : 503);
    } catch (error) { return reject(error instanceof RangeError ? 400 : 503); }
  }

  async #sessionReply(action: "np" | "queue", requested: number, current: string | null, upcoming: string[], expires: number,
    guild = "", opened_ms?: number, requesters: (string | null)[] = []): Promise<Response> {
    const song = async (mbid: string) => {
      const metadata = await listenMetadata(this.env, mbid).catch(() => undefined);
      return { mbid, title: metadata?.track.track_name.slice(0, 256) || mbid, artist: metadata?.track.artist_name.slice(0, 256) || "Unknown artist" };
    };
    const pages = Math.max(1, Math.ceil(upcoming.length / PAGE_SIZE));
    const page = Math.min(pages, requested);
    const start = (page - 1) * PAGE_SIZE, end = page * PAGE_SIZE;
    const result = action === "np" ? { kind: "now_playing", song: current ? await song(current) : null }
      : { kind: "queue", page, pages, songs: await Promise.all(upcoming.slice(start, end).map(song)) };
    if (result.songs) {
      const ids = requesters.slice(start, end);
      const visible = await visibleRequesters(
        this.env, guild, opened_ms, ids.flatMap((id) => id ?? []), Math.min(expires - 500, Date.now() + 1_500),
      );
      Object.assign(result, { songs: result.songs.map((row, i) => {
        const requester = ids[i];
        return requester && visible.has(requester) ? { ...row, requester } : row;
      }) });
    }
    const headers = { "cache-control": "no-store" };
    return Date.now() < expires ? Response.json(result, { headers }) : new Response(null, { status: 408, headers });
  }

  override async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (request.method !== "POST" || ![LEGACY_SETTINGS, SETTINGS_ROUTE, RESERVE, PLAY_ROUTE, SESSION_ROUTE].includes(url.pathname) || request.url.includes("?")) return new Response(null, { status: 404 });
    const signed = await verifiedNonce(request, this.env.MUSIC_CONTROL_HMAC ?? "", Math.floor(Date.now() / 1000));
    if (!signed || !claimNonce(this.ctx.storage, signed)) return new Response(null, { status: 401 });
    if (url.pathname === PLAY_ROUTE) return this.#play(signed.body);
    if (url.pathname === SESSION_ROUTE) return this.#command(signed.body);
    if (url.pathname === RESERVE) {
      const body = new TextDecoder().decode(signed.body);
      let candidate;
      try { candidate = JSON.parse(body); } catch { return new Response(null, { status: 400 }); }
      const turn = this.#autoplayTurn();
      if (!turn || candidate?.attempt_id !== turn.attempt || candidate.guild_id !== this.env.MUSIC_GUILD_ID) {
        return new Response(null, { status: 409 });
      }
      const accepted = await this.#bot(turn.identity).reserveAutoplay(turn.epoch, body, turn.expires);
      return accepted ? Response.json(turn.attempt, { headers: { "cache-control": "no-store" } }) : new Response(null, { status: 409 });
    }
    const legacy = url.pathname === LEGACY_SETTINGS;
    const change = settingsChange(signed.body, legacy);
    if (!change) return new Response(null, { status: 400 });
    try {
      const { stay_247, pause_when_empty, autoplay_mode, accent } = await this.updateSettings(change.guild_id, change);
      return Response.json(legacy ? { autoplay: autoplay_mode === "radio", accent } : { stay_247, pause_when_empty, autoplay_mode, accent },
        { headers: { "cache-control": "no-store" } });
    } catch (error) {
      if (error instanceof RangeError) return new Response(null, { status: 400 });
      throw error;
    }
  }

  async settings(): Promise<MusicSettings> {
    const row = this.sql.exec<{ stay_247: number; pause_when_empty: number; autoplay: number; accent: MusicSettings["accent"]; small_art: number }>(
      "SELECT stay_247, pause_when_empty, autoplay, accent, small_art FROM settings").one();
    const autoplay_mode = row.autoplay === AUTOPLAY_SETTING.radio ? "radio" : row.autoplay === AUTOPLAY_SETTING.similar ? "similar" : "off";
    return { stay_247: row.stay_247 === 1, pause_when_empty: row.pause_when_empty === 1,
      autoplay_mode, accent: row.accent === "off" ? "off" : "cover", small_art: row.small_art === 1 };
  }

  autoplayRevision(identity: number, epoch: number, mode: ActiveAutoplay = "radio"): number | null {
    return this.#autoplayRevision(identity, epoch, Date.now() + 1, mode);
  }

  #autoplayRevision(identity: number, epoch: number, expires: number, mode: ActiveAutoplay): number | null {
    if (mode !== "radio" && (mode !== "similar" || this.env.MUSIC_SIMILAR_AUTOPLAY !== "1")) return null;
    if (!this.#rows("SELECT identity FROM slots WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires >= ? AND identity <= ?",
      identity, epoch, expires, poolSize(this.env)).length) return null;
    return this.#rows<{ revision: number }>("SELECT revision FROM settings WHERE autoplay = ?", AUTOPLAY_SETTING[mode])[0]?.revision ?? null;
  }

  admitAutoplay(guild: string, identity: number, epoch: number, revision: number, attempt: string, mode: ActiveAutoplay = "radio"): number | null {
    this.#bind(guild);
    const expires = Date.now() + AUTOPLAY_TURN_MS;
    if (typeof attempt !== "string" || !/^[0-9a-f]{32}$/.test(attempt) || typeof revision !== "number"
      || this.#autoplayRevision(identity, epoch, expires, mode) !== revision || this.#switchWriters || this.#autoplayTurn()) return null;
    this.sql.exec("INSERT OR REPLACE INTO autoplay_turn VALUES (1, ?, ?, ?, ?)", identity, epoch, attempt, expires);
    return expires;
  }

  settleAutoplay(identity: number, epoch: number, attempt: string): void {
    this.sql.exec("DELETE FROM autoplay_turn WHERE identity = ? AND epoch = ? AND attempt = ?", identity, epoch, attempt);
  }

  #autoplayTurn(): AutoplayTurn | undefined {
    return this.#rows<AutoplayTurn>("SELECT identity, epoch, attempt, expires FROM autoplay_turn WHERE expires > ?", Date.now())[0];
  }

  async #waitForTurn(turn: AutoplayTurn) {
    await new Promise<void>((resolve) => setTimeout(resolve, Math.max(0, turn.expires - Date.now())));
  }

  /** Resolves once no autoplay turn relies on the switch. Change it before waiting again. */
  async #switchFree() {
    const turn = this.#autoplayTurn();
    if (turn) {
      this.#switchWriters++;
      try { await this.#waitForTurn(turn); } finally { this.#switchWriters--; }
    }
    if (this.#autoplayTurn()) throw RangeError("another autoplay turn");
  }

  /** Turns radio on once a player took a Start Autoplay, unless staff chose a mode since the press read `choices`. */
  async startAutoplay(guild: string, choices: number): Promise<void> {
    this.#bind(guild);
    const setting = this.#autoplaySetting();
    if (setting.choices !== choices || setting.autoplay === AUTOPLAY_SETTING.radio) return;
    await this.#switchFree();
    this.sql.exec("UPDATE settings SET revision = revision + 1, autoplay = ? WHERE choices = ? AND autoplay IS NOT ?",
      AUTOPLAY_SETTING.radio, choices, AUTOPLAY_SETTING.radio);
  }

  #autoplaySetting() {
    return this.sql.exec<{ autoplay: number; choices: number }>("SELECT autoplay, choices FROM settings").one();
  }

  async toggleSetting(guild: string, setting: "stay_247" | "pause_when_empty" | "small_art", press: Pick<Press, "id" | "until">, to?: boolean): Promise<MusicSettings> {
    if (!this.#claimPress({ ...press, guild })) return this.settings();
    return this.updateSettings(guild, { [setting]: to ?? !(await this.settings())[setting] });
  }

  async updateSettings(guild: string, change: Partial<MusicSettings>): Promise<MusicSettings> {
    this.#bind(guild);
    const { autoplay_mode, pause_when_empty, small_art } = change;
    const stay_247 = pause_when_empty === true ? true : change.stay_247;
    const accent = (change.accent as string | undefined) === "state" ? "cover" : change.accent;
    if (autoplay_mode !== undefined && autoplay_mode !== "off" && autoplay_mode !== "similar" && autoplay_mode !== "radio") throw RangeError("invalid autoplay");
    if (stay_247 !== undefined && typeof stay_247 !== "boolean") throw RangeError("invalid 24/7 mode");
    if (pause_when_empty !== undefined && typeof pause_when_empty !== "boolean") throw RangeError("invalid pause mode");
    if (small_art !== undefined && typeof small_art !== "boolean") throw RangeError("invalid art size");
    if (accent !== undefined && accent !== "cover" && accent !== "off") throw RangeError("invalid accent");
    if (autoplay_mode !== undefined) await this.#switchFree();
    const mode = autoplay_mode === undefined ? null : AUTOPLAY_SETTING[autoplay_mode];
    this.sql.exec(`UPDATE settings SET revision = revision + (autoplay IS NOT coalesce(?, autoplay)), choices = choices + ?,
      autoplay = coalesce(?, autoplay), stay_247 = coalesce(?, stay_247),
      pause_when_empty = coalesce(?, pause_when_empty), accent = coalesce(?, accent), small_art = coalesce(?, small_art)`,
      mode, Number(mode !== null), mode, stay_247 === undefined ? null : Number(stay_247),
      pause_when_empty === undefined ? null : Number(pause_when_empty), accent ?? null, small_art === undefined ? null : Number(small_art));
    if ([accent, small_art, stay_247, pause_when_empty].some((value) => value !== undefined)) {
      const live = this.#rows<{ identity: number; epoch: number }>("SELECT identity, epoch FROM slots WHERE stopping = 0 AND expires > ? AND identity <= ?",
        Date.now(), poolSize(this.env));
      for (const { identity, epoch } of live) void this.#bot(identity).refreshSettings(epoch).catch(() => {});
    }
    return this.settings();
  }

  async #reap(slot: Slot): Promise<boolean> {
    const now = Date.now();
    if (this.#rows("UPDATE slots SET stopping = ? WHERE identity = ? AND epoch = ? AND expires <= ? AND stopping <= ? RETURNING identity",
      now, slot.identity, slot.epoch, now, now - STOP_CLAIM_MS).length !== 1) return false;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      stopped = await Promise.race([this.#bot(slot.identity).stopAndConfirm(slot.epoch),
        new Promise<boolean>((resolve) => { timer = setTimeout(() => resolve(false), STOP_TIMEOUT_MS); })]);
    } catch { } finally { clearTimeout(timer); }
    if (stopped) this.#ended(slot.identity, slot.epoch);
    else this.sql.exec("UPDATE slots SET stopping = ? WHERE identity = ? AND epoch = ? AND stopping = ?",
      Date.now() - STOP_CLAIM_MS + MINUTE, slot.identity, slot.epoch, now);
    return stopped;
  }

  #nextDue(now: number): number {
    const { due } = this.sql.exec<{ due: number | null }>(
      `SELECT min(due) AS due FROM (SELECT min(CASE WHEN stopping > 0 THEN stopping + ? ELSE expires END) AS due FROM slots WHERE expires IS NOT NULL
        UNION ALL SELECT min(due) FROM cards WHERE ended IS NOT NULL
        UNION ALL SELECT min(coalesce(due, saved + ?)) FROM resume)`, STOP_CLAIM_MS, RESUME_STALE_MS).one();
    return Math.min(due ?? Infinity, this.#scrobbler.nextDue(now));
  }

  async #arm() {
    const now = Date.now();
    await this.#armAt(Math.max(this.#nextDue(now), now));
  }

  async #armAt(next: number) {
    const pending = await this.ctx.storage.getAlarm();
    if (next !== Infinity && (pending === null || next < pending)) await this.ctx.storage.setAlarm(next);
  }

  async #reconcileAlarm() {
    const pending = await this.ctx.storage.getAlarm();
    const now = Date.now();
    const next = this.#nextDue(now);
    if (next === Infinity) {
      if (pending !== null) await this.ctx.storage.deleteAlarm();
      return;
    }
    const target = Math.max(next, now);
    if (pending !== target) await this.ctx.storage.setAlarm(target);
  }

  override async alarm() {
    const now = Date.now();
    await Promise.all([this.#reapExpired(now), this.#cleanCards(now), this.#restoreDue(now), this.#scrobbler.alarm()]);
    await this.#reconcileAlarm();
  }

  async #reapExpired(now: number) {
    const stops = this.#rows<Slot>("SELECT * FROM slots WHERE expires <= ? AND stopping <= ?", now, now - STOP_CLAIM_MS)
      .map((slot) => this.#reap(slot));
    await this.#arm();
    await Promise.all(stops);
  }

  async #cleanCards(now: number) {
    const cards = this.#rows<Card>("SELECT * FROM cards WHERE ended IS NOT NULL AND due <= ? ORDER BY due LIMIT ?", now, CLEANUPS_PER_ALARM);
    for (const card of cards) {
      this.sql.exec("UPDATE cards SET due = ? WHERE marker = ?", now + retryDelay(card.failures + 1, now - card.ended), card.marker);
    }
    await this.#arm();
    // Neighbours in a channel's history run back to back, so one page can serve them all.
    cards.sort((a, b) => a.identity - b.identity || Number(BigInt(a.channel) - BigInt(b.channel))
      || Number(BigInt(scannedTo(a)) - BigInt(scannedTo(b))));
    const shared: { page?: HistoryPage | undefined } = {};
    const limited = new Map<number, number>();
    for (const card of cards) {
      const until = limited.get(card.identity);
      if (until === undefined) {
        const limit = await this.#cleanCard(card, now, shared);
        if (limit !== undefined) limited.set(card.identity, limit);
      } else this.sql.exec("UPDATE cards SET due = max(due, ?) WHERE marker = ?", until, card.marker);
    }
  }

  async #cleanCard(card: Card, now: number, shared: { page?: HistoryPage | undefined }): Promise<number | undefined> {
    const token = this.env[`MUSIC_BOT_TOKEN_${card.identity}`];
    try {
      if (!token) fail("unconfigured");
      const self = await this.#botUser(card.identity, token);
      const ours = (message: Record<string, unknown> | undefined) => !!message && (message.author as { id?: unknown } | undefined)?.id === self
        && message.channel_id === card.channel && SNOWFLAKE.test(String(message.id)) && carries(message.components, card.marker);
      const remove = async (id: string) => {
        const response = await discord(token, `/channels/${card.channel}/messages/${id}`, "DELETE");
        if (response.status === 204) return;
        if (response.status === 429) await rateLimited("delete", response);
        if (!await gone(response, UNKNOWN_MESSAGE, UNKNOWN_CHANNEL)) fail(`delete_${response.status}`);
      };
      if (card.message) {
        const message = await this.#read(token, `/channels/${card.channel}/messages/${card.message}`, "message", [UNKNOWN_MESSAGE, UNKNOWN_CHANNEL]);
        if (message !== GONE && ours(message as Record<string, unknown>)) await remove(card.message);
        this.sql.exec("UPDATE cards SET message = NULL, due = ? WHERE marker = ?", now, card.marker);
        return;
      }
      const scan = card.cursor === null ? now : card.scan!;
      // A pass counts only if the bot could read history before its first page and after its last:
      // without Read Message History, Discord answers with an empty page.
      const proven = async () => {
        const readable = await this.#canReadHistory(token, self, card.channel);
        if (readable === false) fail("history_unreadable");
        return readable === true;
      };
      let page = shared.page;
      if (!page || !covers(page, card)) {
        shared.page = undefined;
        const after = scannedTo(card), opened = card.cursor === null;
        if (opened && !await proven()) return this.#retire(card.marker);
        const messages = await this.#read(token, `/channels/${card.channel}/messages?limit=100&after=${after}`, "history", [UNKNOWN_CHANNEL], HISTORY_BYTES);
        if (messages === GONE) return this.#retire(card.marker);
        if (!Array.isArray(messages) || messages.length > 100) fail("history_shape");
        const ids = messages.map((message) => String(message?.id));
        if (messages.some((message, index) => !SNOWFLAKE.test(ids[index]!) || BigInt(ids[index]!) <= BigInt(after)
          || message?.channel_id !== card.channel || typeof message?.author?.id !== "string" || !SNOWFLAKE.test(message.author.id)
          || (message.author.id === self && !Array.isArray(message.components)))) fail("history_shape");
        const cursor = ids.reduce((max, id) => (BigInt(id) > BigInt(max) ? id : max), after);
        page = shared.page = { identity: card.identity, channel: card.channel, after, cursor, messages, opened, closed: false };
      }
      // Delete every copy: a create retried past its nonce window can leave two.
      for (const message of page.messages.filter(ours)) await remove(String(message.id));
      if (page.messages.length === 100 && BigInt(page.cursor) < BigInt(snowflakeAt(scan))) {
        this.sql.exec("UPDATE cards SET cursor = ?, scan = ?, due = ? WHERE marker = ?", page.cursor, scan, now, card.marker);
        return;
      }
      if (!page.closed) {
        // Shared again only once this check passes: a later check cannot vouch for a page this one could not.
        shared.page = undefined;
        if (!await proven()) return this.#retire(card.marker);
        page.closed = true;
        // An empty page is also Discord's answer when history was unreadable for just that read, so it serves one record only.
        if (page.messages.length) shared.page = page;
      }
      const begun = card.begun ?? card.started;
      const settled = card.state !== "unresolved" || scan >= begun + SETTLED_MS;
      if (settled && card.proofs >= 1) return this.#retire(card.marker);
      this.sql.exec("UPDATE cards SET cursor = NULL, scan = NULL, proofs = ?, due = ? WHERE marker = ?",
        settled ? card.proofs + 1 : 0, settled ? now + MINUTE : Math.max(now + MINUTE, begun + SETTLED_MS), card.marker);
    } catch (error) {
      const failures = card.failures + 1;
      const exhausted = now - card.ended >= DAY;
      if (exhausted && !card.alerted) {
        console.error(JSON.stringify({ event: "music_card_cleanup_exhausted", failures, state: card.state,
          reason: error instanceof CleanupError ? error.message : "unexpected" }));
      }
      const wait = error instanceof CleanupError ? error.retryAfter : undefined;
      const limit = wait === undefined ? undefined : Date.now() + wait;
      this.sql.exec("UPDATE cards SET failures = ?, alerted = ?, due = ? WHERE marker = ?",
        failures, Number(exhausted || card.alerted === 1), Math.max(now + retryDelay(failures, now - card.ended), limit ?? 0), card.marker);
      if (exhausted && !card.alerted && !await notifyOps(this.env, "music_card_cleanup_exhausted")) {
        this.sql.exec("UPDATE cards SET alerted = 0 WHERE marker = ?", card.marker);
      }
      return limit;
    }
  }

  async #read(token: string, path: string, label: string, gones: number[] = [], limit = READ_BYTES): Promise<unknown> {
    const response = await discord(token, path);
    if (response.status !== 200) {
      if (response.status === 429) await rateLimited(label, response);
      if (await gone(response, ...gones)) return GONE;
      fail(`${label}_${response.status}`);
    }
    const body = await readBoundedText(response, limit).catch(() => fail(`${label}_json`));
    if (body === null) fail(`${label}_size`);
    try {
      return JSON.parse(body);
    } catch {
      fail(`${label}_json`);
    }
  }

  async #canReadHistory(token: string, self: string, channel: string): Promise<boolean | null> {
    const { guild } = this.sql.exec<{ guild: string }>("SELECT guild FROM meta").one();
    const read = await this.#read(token, `/channels/${channel}`, "channel", [UNKNOWN_CHANNEL]);
    if (read === GONE) return null;
    const target = read as Record<string, unknown>;
    const server = await this.#read(token, `/guilds/${guild}`, "guild") as Record<string, unknown>;
    const member = await this.#read(token, `/guilds/${guild}/members/${self}`, "member") as Record<string, unknown>;
    try {
      if (target.guild_id !== guild) return false;
      const permissions = channelPermissions(guild, self, server, target, member);
      return (permissions & VIEW_CHANNEL) !== 0n && (permissions & READ_MESSAGE_HISTORY) !== 0n;
    } catch {
      fail("permissions_shape");
    }
  }

  #retire(marker: string): undefined {
    this.sql.exec("DELETE FROM cards WHERE marker = ?", marker);
  }

  private readonly botUsers = new Map<number, string>();

  async #botUser(identity: number, token: string): Promise<string> {
    const known = this.botUsers.get(identity);
    if (known) return known;
    const id = (await this.#read(token, "/users/@me", "bot_user") as { id?: unknown } | null)?.id;
    if (typeof id !== "string" || !SNOWFLAKE.test(id)) fail("bot_user_shape");
    this.botUsers.set(identity, id);
    return id;
  }
}
