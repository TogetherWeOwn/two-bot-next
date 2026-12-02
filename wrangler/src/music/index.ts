import { DurableObject } from "cloudflare:workers";
import { verifiedNonce } from "./control.ts";

interface Env {
  CATALOGUE: DurableObjectNamespace<Catalogue>;
  MUSIC_CONTROL_HMAC: string;
  NNTUNE_API_BASE: string;
  NNTUNE_API_KEY: string;
}

const HOUR = 60 * 60 * 1000;
const RETRY = 60 * 1000;
const MBID = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i;

function route({ url, method }: Request) {
  const target = new URL(url);
  if (target.search.length > 1024) return;
  if (method === "GET" && target.pathname === "/internal/search") return "search";
  if (method === "POST" && target.pathname === "/internal/catalogue/sync" && !target.search) return "sync";
}

export default {
  fetch(request: Request, env: Env) {
    if (!route(request)) return new Response(null, { status: 404 });
    return env.CATALOGUE.getByName("nntune").fetch(request);
  },
};

function boundedText(value: unknown): string {
  if (typeof value !== "string" || value.length > 1024) throw Error("invalid catalogue text");
  return value;
}

function trackRow(value: Record<string, unknown>) {
  const ids = [value.mbid, value.release_mbid, value.artist_mbid ?? ""].map(boundedText);
  if (!MBID.test(ids[0]!) || !MBID.test(ids[1]!) || (ids[2] && !MBID.test(ids[2]))) throw Error("invalid catalogue ID");
  const credits = value.artist_credit ?? [];
  if (!Array.isArray(credits) || credits.length > 24) throw Error("invalid artist credits");
  const names = credits.map((credit) => boundedText(credit.name));
  return [...ids.map((id) => id.toLowerCase()), boundedText(value.title), boundedText(value.artist ?? ""),
    boundedText(value.release), names.join(" ")];
}

async function page(env: Env, cursor: string | null) {
  const base = new URL(env.NNTUNE_API_BASE);
  if (base.origin !== env.NNTUNE_API_BASE.replace(/\/$/, "") || base.protocol !== "https:"
    || base.port || !(base.hostname === "nntune.com" || base.hostname.endsWith(".nntune.com"))
    || !env.NNTUNE_API_KEY?.startsWith("ntk_")) throw Error("invalid NNTune configuration");
  const url = new URL("/v1/tracks", base);
  if (cursor !== null) url.searchParams.set("cursor", cursor);
  const response = await fetch(url, {
    headers: { authorization: `Bearer ${env.NNTUNE_API_KEY}` },
    redirect: "manual", signal: AbortSignal.timeout(10_000),
  });
  if (response.status !== 200 || !response.body) throw Error("catalogue response failed");
  const reader = response.body.getReader();
  const buffer = new Uint8Array(512 * 1024);
  let size = 0;
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buffer.set(value, size);
      size += value.byteLength;
    }
  } finally {
    await reader.cancel();
  }
  const { tracks, next_cursor: next } = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(buffer.subarray(0, size)));
  if (!Array.isArray(tracks) || tracks.length > 100 || !(next === null
    || (typeof next === "string" && /^[\x21-\x7e]{1,2048}$/.test(next)))) throw Error("invalid catalogue page");
  return { rows: tracks.map(trackRow), next: next as string | null };
}

export class Catalogue extends DurableObject<Env> {
  private readonly sql = this.ctx.storage.sql;
  private syncing = false;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.sql.exec(`
      CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY, published INTEGER, synced INTEGER, cursor TEXT, clock INTEGER, alerted INTEGER);
      INSERT OR IGNORE INTO state VALUES (1, 0, 0, NULL, 0, 0);
      CREATE TABLE IF NOT EXISTS nonces (nonce TEXT PRIMARY KEY, expires INTEGER NOT NULL);
      CREATE TABLE IF NOT EXISTS cursors (cursor TEXT PRIMARY KEY);
    `);
    for (const slot of [0, 1]) {
      this.sql.exec(`CREATE VIRTUAL TABLE IF NOT EXISTS tracks${slot}
        USING fts5(mbid UNINDEXED, release_mbid UNINDEXED, artist_mbid UNINDEXED, title, artist, release, credits,
          tokenize='unicode61 remove_diacritics 2')`);
      this.sql.exec(`CREATE TABLE IF NOT EXISTS ids${slot} (mbid TEXT PRIMARY KEY)`);
    }
  }

  private state() {
    return this.sql.exec<{ published: number; synced: number; cursor: string | null; clock: number; alerted: number }>(
      "SELECT published, synced, cursor, clock, alerted FROM state WHERE id = 1",
    ).one();
  }

  protected schedule(delay: number) {
    return this.ctx.storage.setAlarm(Date.now() + delay);
  }

  async fetch(request: Request) {
    const action = route(request);
    if (!action) return new Response(null, { status: 404 });
    const target = new URL(request.url);
    const query = target.searchParams.get("q") ?? "";
    if (query.length > 160) return new Response(null, { status: 400 });
    const now = () => Math.max(this.state().clock, Math.floor(Date.now() / 1000));
    const signed = await verifiedNonce(request, this.env.MUSIC_CONTROL_HMAC, now());
    if (signed && request.body && !(await request.body.getReader().read()).done) return new Response(null, { status: 400 });
    const claimed = signed && this.ctx.storage.transactionSync(() => {
      const time = now();
      if (Math.abs(time - signed.time) > 60) return false;
      this.sql.exec("UPDATE state SET clock = ?", time);
      this.sql.exec("DELETE FROM nonces WHERE expires < ?", time);
      return this.sql.exec("INSERT OR IGNORE INTO nonces VALUES (?, ?) RETURNING nonce", signed.nonce, time + 120).toArray().length === 1;
    });
    if (!claimed) return new Response(null, { status: 401 });
    if (action === "sync") {
      if (!this.syncing) await this.schedule(0);
      return new Response(null, { status: 202 });
    }
    if (!this.syncing && await this.ctx.storage.getAlarm() === null) await this.schedule(0);
    const tokens = query.normalize("NFKC").match(/[\p{L}\p{N}\p{M}]+/gu)?.slice(0, 8) ?? [];
    const table = this.state().published === 0 ? "tracks0" : "tracks1";
    const results = tokens.length ? this.sql.exec(
      `SELECT mbid, title, artist, release FROM ${table} WHERE ${table} MATCH ?
       ORDER BY bm25(${table}, 0, 0, 0, 5, 3, 1, 3), mbid LIMIT 25`,
      tokens.map((token) => `"${token}"*`).join(" AND "),
    ).toArray() : [];
    return Response.json(results, { headers: { "cache-control": "no-store" } });
  }

  async alarm() {
    if (this.syncing) return;
    this.syncing = true;
    try {
      await this.refresh();
    } finally {
      this.syncing = false;
    }
  }

  private async refresh() {
    const { cursor, published, synced, alerted } = this.state();
    const slot = published === 0 ? 1 : 0;
    await this.schedule(RETRY);
    try {
      const { rows, next } = await page(this.env, cursor);
      this.ctx.storage.transactionSync(() => {
        if (cursor === null) {
          this.sql.exec(`DELETE FROM tracks${slot}; DELETE FROM ids${slot}; DELETE FROM cursors`);
        }
        if (next !== null) {
          const { rowid } = this.sql.exec<{ rowid: number }>("INSERT INTO cursors VALUES (?) RETURNING rowid", next).one();
          if (rowid >= 10_000) throw Error("catalogue page limit exceeded");
        }
        for (const row of rows) {
          const fresh = this.sql.exec(`INSERT OR IGNORE INTO ids${slot} VALUES (?) RETURNING mbid`, row[0]!).toArray();
          if (fresh.length) this.sql.exec(`INSERT INTO tracks${slot} VALUES (?, ?, ?, ?, ?, ?, ?)`, ...row);
        }
        if (next === null) {
          this.sql.exec("UPDATE state SET published = ?, synced = ?, cursor = NULL", slot, Date.now());
        } else {
          this.sql.exec("UPDATE state SET cursor = ?", next);
        }
      });
      await this.schedule(next === null ? 6 * HOUR : 1);
    } catch {
      this.sql.exec("UPDATE state SET cursor = NULL");
      const now = Date.now();
      if (now - synced >= 24 * HOUR && now - alerted >= 6 * HOUR) {
        this.sql.exec("UPDATE state SET alerted = ?", now);
        console.warn("Music catalogue has no successful refresh in 24 hours");
      }
    }
  }
}
