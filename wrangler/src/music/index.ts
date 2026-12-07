import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";
import { catalogueReceiptMac, claimNonce, MAX_CONTROL_BODY, PLAY_ROUTE, SESSION_ROUTE, verifiedNonce } from "./control.ts";
import { LEGACY_SETTINGS, SETTINGS_ROUTE, SNOWFLAKE, type GuildMusic } from "./guild.ts";
import { interaction, type InteractionEnv } from "./interactions.ts";
import { notifyOps } from "./ops-alert.ts";
import { isSmoke, smoke, type SmokeEnv } from "./staging.ts";
import { MBID, nntuneApi, requestTrack, searchTracks, type NntuneEnv } from "./nntune.ts";
import { withRequestId } from "../worker-request-id.ts";

export { MusicBot } from "./bot.ts";
export { GuildMusic } from "./guild.ts";
export { ContainerProxy } from "@cloudflare/containers";

const utf8 = new TextEncoder();

interface Env extends NntuneEnv {
  CATALOGUE: DurableObjectNamespace<Catalogue>;
  GUILD_MUSIC: DurableObjectNamespace<GuildMusic>;
  MUSIC_GUILD_ID?: string;
  MUSIC_CONTROL_HMAC: string;
  TWO_BOT?: Fetcher;
  MUSIC_CATALOGUE_HMAC?: string;
  CF_VERSION_METADATA?: WorkerVersionMetadata;
}

const HOUR = 60 * 60 * 1000;
const RETRY = 60 * 1000;
const CATALOGUE_PAGE_SIZE = 100;
const MAX_CATALOGUE_PAGES = 10_000;
const COVERAGE_WINDOW = 10 * 60 * 1000;
const MAX_QUERY_CHARS = 160;
const CURSOR = /^[\x21-\x7e]{1,2048}$/;
const MAX_LABELS = 8; // per kind, per recording
const MAX_LABEL_CHARS = 64;
const LABEL_WINDOW = 8; // recordings read on each side of a random point in a label

/** A failure that says nothing about the cursor, so the refresh resumes from it. */
class Transient extends Error {}

function route({ url, method }: Request) {
  const target = new URL(url);
  // Member-typed text travels only in the signed body, never the URL that logs record.
  if (method !== "POST" || target.href.includes("?")) return;
  if (target.pathname === "/internal/search") return "search";
  if (target.pathname === "/internal/request") return "request";
  if (target.pathname === "/internal/catalogue/sync") return "sync";
  if (target.pathname === LEGACY_SETTINGS || target.pathname === SETTINGS_ROUTE) return "settings";
  if (target.pathname === PLAY_ROUTE) return "play";
  if (target.pathname === SESSION_ROUTE) return "control";
  if (target.pathname === "/internal/autoplay/reserve") return "reserve";
}

function coverageRequest(request: Request) {
  const url = new URL(request.url);
  return request.method === "POST" && url.pathname === "/release/catalogue" && !url.href.includes("?");
}

async function verifiedCoverage(request: Request, env: Env) {
  const key = env.MUSIC_CATALOGUE_HMAC;
  if (!key || key.toLowerCase() === env.MUSIC_CONTROL_HMAC?.toLowerCase()) return;
  const signed = await verifiedNonce(request, key, Math.floor(Date.now() / 1000), "catalogue");
  if (signed) return { signed, key };
}

async function forwardCoverage(request: Request, env: Env) {
  const proof = await verifiedCoverage(request, env);
  if (!proof) return new Response(null, { status: 401 });
  return env.CATALOGUE.getByName("nntune").fetch(new Request(request, { body: proof.signed.body }));
}

// Internal control routes are reachable only through the MusicControl
// service-binding entrypoint. The public release probe uses its own key.
export default {
  fetch: (request: Request, env: SmokeEnv & InteractionEnv & Env, ctx: ExecutionContext) =>
    withRequestId(request, (incoming, requestId) => coverageRequest(incoming) && env.MUSIC_CATALOGUE_HMAC
      ? forwardCoverage(incoming, env)
      : isSmoke(incoming) ? smoke(incoming, env) : interaction(incoming, env, ctx, requestId), ctx),
} satisfies ExportedHandler<SmokeEnv & InteractionEnv & Env>;

/** two-bot's signed control calls arrive here over its MUSIC_CONTROL binding. */
export class MusicControl extends WorkerEntrypoint<Env> {
  override fetch(request: Request) {
    const action = route(request);
    if (!action) return new Response(null, { status: 404 });
    if (action === "search" || action === "sync" || action === "request") return this.env.CATALOGUE.getByName("nntune").fetch(request);
    // One deployment serves one guild, so its settings live in that guild's object.
    const guild = this.env.MUSIC_GUILD_ID ?? "";
    if (!SNOWFLAKE.test(guild)) return new Response(null, { status: 503 });
    return this.env.GUILD_MUSIC.getByName(guild).fetch(request);
  }
}

/** The longest a search may ask to stay rankable: the relay's own forward window. */
export const MAX_SEARCH_TTL_MS = 10_000;

/**
 * A `{"q": "...", "expires_at_ms": <unix ms>}` search body: at most
 * MAX_QUERY_CHARS characters, and an expiry no further out than
 * MAX_SEARCH_TTL_MS. A search with no expiry is refused.
 */
function searchBody(body: Uint8Array, now: number): { q: string; expires: number } | undefined {
  try {
    const parsed: unknown = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(body));
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return;
    const keys = Object.keys(parsed).sort().join();
    if (keys !== "expires_at_ms,q") return;
    const { q, expires_at_ms: expires } = parsed as { q: unknown; expires_at_ms: unknown };
    if (typeof q !== "string" || q.length > MAX_QUERY_CHARS) return;
    if (Number.isSafeInteger(expires) && (expires as number) > 0 && (expires as number) <= now + MAX_SEARCH_TTL_MS) {
      return { q, expires: expires as number };
    }
  } catch { /* malformed */ }
}

/** A `{"mbid": "...", "expires_at_ms": <unix ms>}` request body, with the same expiry rule as a search. */
function requestBody(body: Uint8Array, now: number): { mbid: string; expires: number } | undefined {
  try {
    const parsed: unknown = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(body));
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed) || Object.keys(parsed).sort().join() !== "expires_at_ms,mbid") return;
    const { mbid, expires_at_ms: expires } = parsed as { mbid: unknown; expires_at_ms: unknown };
    if (typeof mbid === "string" && MBID.test(mbid) && Number.isSafeInteger(expires) && (expires as number) > 0
      && (expires as number) <= now + MAX_SEARCH_TTL_MS) return { mbid: mbid.toLowerCase(), expires: expires as number };
  } catch { /* malformed */ }
}

/** Whole, best-ranked rows that fit the control path's 64 KiB relay cap. */
export function fitted(rows: unknown[]): string {
  let body = JSON.stringify(rows);
  while (utf8.encode(body).length > MAX_CONTROL_BODY) body = JSON.stringify(rows = rows.slice(0, -1));
  return body;
}

function boundedText(value: unknown): string {
  if (typeof value !== "string" || value.length > 1024) throw Error("invalid catalogue text");
  return value;
}

/** Optional NNTune genre or tag names: normalized, bounded and deduplicated. Anything else is ignored. */
function labels(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const found = new Set<string>();
  for (const item of value.slice(0, 64)) {
    const label = typeof item === "string" ? item.normalize("NFKC").trim().toLowerCase() : "";
    if (label && label.length <= MAX_LABEL_CHARS && found.size < MAX_LABELS) found.add(label);
  }
  return [...found];
}

/**
 * The search row, plus the optional `release_group_mbid`, `genres` and `tags` that autoplay uses when NNTune
 * supplies them. A missing or malformed optional field is dropped; it never fails the page.
 */
function trackRow(value: Record<string, unknown>) {
  const ids = [value.mbid, value.release_mbid, value.artist_mbid ?? ""].map(boundedText);
  if (!MBID.test(ids[0]!) || !MBID.test(ids[1]!) || (ids[2] && !MBID.test(ids[2]))) throw Error("invalid catalogue ID");
  const credits = value.artist_credit ?? [];
  if (!Array.isArray(credits) || credits.length > 24) throw Error("invalid artist credits");
  const names = credits.map((credit) => boundedText(credit.name));
  const group = value.release_group_mbid;
  return {
    columns: [...ids.map((id) => id.toLowerCase()), boundedText(value.title), boundedText(value.artist ?? ""),
      boundedText(value.release), names.join(" ")],
    group: typeof group === "string" && MBID.test(group) ? group.toLowerCase() : null,
    labels: [...labels(value.genres).map((label) => ["g", label]), ...labels(value.tags).map((label) => ["t", label])],
  };
}

async function page(env: Env, cursor: string | null) {
  let response: Response;
  try {
    const { base, headers } = nntuneApi(env);
    const url = new URL("/v1/tracks", base);
    // The unpaginated endpoint returns an array; limit opts into cursor pages.
    url.searchParams.set("limit", String(CATALOGUE_PAGE_SIZE));
    if (cursor !== null) url.searchParams.set("cursor", cursor);
    response = await fetch(url, {
      headers,
      redirect: "manual", signal: AbortSignal.timeout(10_000),
    });
  } catch (cause) {
    throw new Transient("catalogue request failed", { cause });
  }
  // Rate limits and server errors are upstream outages; any other refusal
  // (a redirect, or a 4xx for an expired cursor) restarts the scan.
  if (response.status === 429 || response.status >= 500) throw new Transient("catalogue upstream unavailable");
  if (response.status !== 200 || !response.body) throw Error("catalogue response failed");
  const reader = response.body.getReader();
  const buffer = new Uint8Array(512 * 1024);
  let size = 0;
  try {
    for (;;) {
      const { done, value } = await reader.read().catch((cause: unknown) => {
        throw new Transient("catalogue body failed", { cause });
      });
      if (done) break;
      buffer.set(value, size);
      size += value.byteLength;
    }
  } finally {
    // A failed stream rejects cancel() with its own error, which would mask the Transient.
    await reader.cancel().catch(() => {});
  }
  const { items, next_cursor: next } = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(buffer.subarray(0, size)));
  if (!Array.isArray(items) || items.length > CATALOGUE_PAGE_SIZE || !(next === null
    || (typeof next === "string" && CURSOR.test(next)))) throw Error("invalid catalogue page");
  return { rows: items.map(trackRow), next: next as string | null };
}

async function fingerprint(sql: SqlStorage, table: string) {
  const { rows } = sql.exec<{ rows: number }>(`SELECT count(*) AS rows FROM ${table}`).one();
  if (rows > MAX_CATALOGUE_PAGES * CATALOGUE_PAGE_SIZE) throw Error("invalid catalogue evidence");
  const canonical = new Uint8Array(rows * 37);
  const ids = sql.exec<{ mbid: string }>(`SELECT DISTINCT lower(mbid) AS mbid FROM ${table} ORDER BY 1`);
  let count = 0;
  for (const { mbid } of ids) {
    if (!MBID.test(mbid)) throw Error("invalid catalogue evidence");
    const offset = count * 37;
    utf8.encodeInto(mbid, canonical.subarray(offset, offset + 36));
    canonical[offset + 36] = 10;
    count++;
  }
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", canonical.subarray(0, count * 37)));
  return { count, sha256: Array.from(digest, (byte) => byte.toString(16).padStart(2, "0")).join("") };
}

export class Catalogue extends DurableObject<Env> {
  private readonly sql = this.ctx.storage.sql;
  private syncing = false;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.sql.exec(`
      CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY, published INTEGER, synced INTEGER, cursor TEXT, alerted INTEGER);
      INSERT OR IGNORE INTO state (id, published, synced, cursor, alerted) VALUES (1, 0, 0, NULL, 0);
      CREATE TABLE IF NOT EXISTS cursors (cursor TEXT PRIMARY KEY);
      CREATE TABLE IF NOT EXISTS artists (
        slot INTEGER, mbid TEXT, artist_mbid TEXT NOT NULL, PRIMARY KEY (slot, mbid)
      ) WITHOUT ROWID;
      CREATE INDEX IF NOT EXISTS artists_match ON artists (slot, artist_mbid, mbid);
      CREATE TABLE IF NOT EXISTS artist_state (id INTEGER PRIMARY KEY, synced INTEGER, cursor TEXT);
      INSERT OR IGNORE INTO artist_state VALUES (1, NULL, NULL);
      CREATE TRIGGER IF NOT EXISTS invalidate_artist_checkpoint AFTER UPDATE OF cursor ON state BEGIN
        UPDATE artist_state SET cursor = NULL,
          synced = CASE WHEN NEW.synced = OLD.synced AND NEW.published = OLD.published THEN synced END WHERE id = 1;
      END;
      CREATE TABLE IF NOT EXISTS release_groups (
        slot INTEGER, mbid TEXT, group_mbid TEXT NOT NULL, PRIMARY KEY (slot, mbid)
      ) WITHOUT ROWID;
      CREATE INDEX IF NOT EXISTS release_groups_match ON release_groups (slot, group_mbid, mbid);
      CREATE TABLE IF NOT EXISTS labels (
        slot INTEGER, mbid TEXT, kind TEXT, label TEXT, PRIMARY KEY (slot, mbid, kind, label)
      ) WITHOUT ROWID;
      CREATE INDEX IF NOT EXISTS labels_match ON labels (slot, kind, label, mbid);
      CREATE TABLE IF NOT EXISTS similar_state (id INTEGER PRIMARY KEY, synced INTEGER, cursor TEXT);
      INSERT OR IGNORE INTO similar_state VALUES (1, NULL, NULL);
      CREATE TRIGGER IF NOT EXISTS invalidate_similar_checkpoint AFTER UPDATE OF cursor ON state BEGIN
        UPDATE similar_state SET cursor = NULL,
          synced = CASE WHEN NEW.synced = OLD.synced AND NEW.published = OLD.published THEN synced END WHERE id = 1;
      END;
    `);
    if (!this.sql.exec("SELECT name FROM pragma_table_info('state') WHERE name = 'started'").toArray().length) {
      this.sql.exec("ALTER TABLE state ADD COLUMN started INTEGER NOT NULL DEFAULT 0");
    }
    for (const slot of [0, 1]) {
      this.sql.exec(`CREATE VIRTUAL TABLE IF NOT EXISTS tracks${slot}
        USING fts5(mbid UNINDEXED, release_mbid UNINDEXED, artist_mbid UNINDEXED, title, artist, release, credits,
          tokenize='unicode61 remove_diacritics 2')`);
      this.sql.exec(`CREATE TABLE IF NOT EXISTS ids${slot} (mbid TEXT PRIMARY KEY)`);
    }
  }

  #state() {
    return this.sql.exec<{ published: number; synced: number; cursor: string | null; alerted: number; started: number }>(
      "SELECT published, synced, cursor, alerted, started FROM state WHERE id = 1",
    ).one();
  }

  /**
   * Indexed lookups against the same publication that serves search: the seed's primary artist,
   * release group, genres and tags, and recordings that share each. A tier is served only while
   * its own index is complete, and null means the seed has none of them.
   */
  similar(seed: string) {
    if (typeof seed !== "string" || !MBID.test(seed)) return null;
    const { published, synced } = this.#state();
    const id = seed.toLowerCase();
    const ready = this.sql.exec<{ artists: number; traits: number }>(
      `SELECT (SELECT synced FROM artist_state WHERE id = 1) = ? AS artists,
              (SELECT synced FROM similar_state WHERE id = 1) = ? AS traits`, synced, synced).one();
    const column = (query: string, ...bindings: (string | number)[]) =>
      this.sql.exec<{ v: string }>(query, ...bindings).toArray().map(({ v }) => v);
    const [artist = null] = ready.artists
      ? column("SELECT artist_mbid AS v FROM artists WHERE slot = ? AND mbid = ?", published, id) : [];
    const [group = null] = ready.traits
      ? column("SELECT group_mbid AS v FROM release_groups WHERE slot = ? AND mbid = ?", published, id) : [];
    const own = ready.traits
      ? this.sql.exec<{ kind: string; label: string }>("SELECT kind, label FROM labels WHERE slot = ? AND mbid = ?", published, id).toArray()
      : [];
    if (!artist && !group && !own.length) return null;
    // A window around a random point keeps a large genre from replaying its lowest IDs.
    const point = crypto.randomUUID();
    const window = (kind: string, label: string) => column(`
      SELECT v FROM (SELECT mbid AS v FROM labels WHERE slot = ? AND kind = ? AND label = ? AND mbid >= ? ORDER BY mbid LIMIT ?)
      UNION SELECT v FROM (SELECT mbid AS v FROM labels WHERE slot = ? AND kind = ? AND label = ? AND mbid < ? ORDER BY mbid DESC LIMIT ?)`,
      published, kind, label, point, LABEL_WINDOW, published, kind, label, point, LABEL_WINDOW);
    return {
      artist_mbid: artist,
      recordings: artist ? column("SELECT mbid AS v FROM artists WHERE slot = ? AND artist_mbid = ? ORDER BY mbid LIMIT 100", published, artist) : [],
      release_group_mbid: group,
      release_group_recordings: group
        ? column("SELECT mbid AS v FROM release_groups WHERE slot = ? AND group_mbid = ? ORDER BY mbid LIMIT 100", published, group) : [],
      genres: own.filter(({ kind }) => kind === "g").map(({ label }) => label),
      tags: own.filter(({ kind }) => kind === "t").map(({ label }) => label),
      label_recordings: [...new Set(own.flatMap(({ kind, label }) => window(kind, label)))].sort(),
    };
  }

  /** An instance field, not a method, so tests can wrap it and RPC cannot call it. */
  protected schedule = (delay: number) => this.ctx.storage.setAlarm(Date.now() + delay);

  async fetch(request: Request) {
    if (coverageRequest(request)) return this.#coverage(request);
    const action = route(request);
    if (action !== "search" && action !== "sync" && action !== "request") return new Response(null, { status: 404 });
    const signed = await verifiedNonce(request, this.env.MUSIC_CONTROL_HMAC, Math.floor(Date.now() / 1000));
    const claimed = signed && claimNonce(this.ctx.storage, signed);
    if (!claimed) return new Response(null, { status: 401 });
    if (action === "sync") {
      if (signed.body.length) return new Response(null, { status: 400 });
      if (!this.syncing) await this.schedule(0);
      return new Response(null, { status: 202 });
    }
    if (action === "request") return this.#request(signed.body);
    const search = searchBody(signed.body, Date.now());
    if (search === undefined) return new Response(null, { status: 400 });
    if (!this.syncing && await this.ctx.storage.getAlarm() === null) await this.schedule(0);
    // Checked last before ranking, so work queued behind the input gate after
    // its caller stopped waiting costs no ranking.
    if (Date.now() >= search.expires) return new Response(null, { status: 408 });
    const live = await this.#live(search);
    if (live) return live;
    const { published, synced } = this.#state();
    // The final page sets synced in the same transaction that publishes the slot.
    if (synced === 0) return new Response(null, { status: 503, headers: { "cache-control": "no-store" } });
    const tokens = search.q.normalize("NFKC").match(/[\p{L}\p{N}\p{M}]+/gu)?.slice(0, 8) ?? [];
    const table = published === 0 ? "tracks0" : "tracks1";
    const results = tokens.length ? this.sql.exec(
      `SELECT mbid, title, artist, release FROM ${table} WHERE ${table} MATCH ?
       ORDER BY bm25(${table}, 0, 0, 0, 5, 3, 1, 3), mbid LIMIT 25`,
      tokens.map((token) => `"${token}"*`).join(" AND "),
    ).toArray() : [];
    return new Response(fitted(results), { headers: { "content-type": "application/json", "cache-control": "no-store" } });
  }

  /**
   * NNTune's live search covers the whole MusicBrainz catalogue and says which tracks are playable. The local
   * index answers only when NNTune is down (5xx, 429, unreachable), so playback search keeps working.
   */
  async #live({ q, expires }: { q: string; expires: number }) {
    const query = [...q.trim()].slice(0, 100).join("");
    const headers = { "content-type": "application/json", "cache-control": "no-store" };
    if ([...query].length < 2) return new Response("[]", { headers });
    // Keep a third of the member's wait for the local index to answer if NNTune stalls.
    const result = await searchTracks(this.env, query, Math.max(1, (expires - Date.now()) * 0.7));
    if (result.status === "transient") {
      console.warn("music_search_fallback");
      return;
    }
    if (result.status === "refused") return new Response(null, { status: 502, headers: { "cache-control": "no-store" } });
    return new Response(fitted(result.tracks), { headers });
  }

  async #request(body: Uint8Array) {
    const request = requestBody(body, Date.now());
    const headers = { "cache-control": "no-store" };
    if (!request) return new Response(null, { status: 400, headers });
    if (Date.now() >= request.expires) return new Response(null, { status: 408, headers });
    const result = await requestTrack(this.env, "recording", request.mbid, Math.max(1, request.expires - Date.now()));
    if (result.status === "ok") return Response.json({ outcome: result.outcome, title: result.title, artist: result.artist_name }, { headers });
    const refusal = { plan_limit: 402, forbidden: 403, conflict: 409, unavailable: 502 }[result.status];
    return new Response(null, { status: refusal, headers });
  }

  async #coverage(request: Request) {
    const proof = await verifiedCoverage(request, this.env);
    if (!proof || !claimNonce(this.ctx.storage, proof.signed)) return new Response(null, { status: 401 });
    const { signed, key } = proof;
    const headers = { "cache-control": "no-store" };
    const stamp = new TextDecoder().decode(signed.body);
    const after = Number(stamp);
    const now = Date.now();
    if (!/^[1-9]\d{0,15}$/.test(stamp) || !Number.isSafeInteger(after)
      || after < now - COVERAGE_WINDOW || after > now + RETRY) {
      return new Response(null, { status: 400, headers });
    }
    const { cursor, started, synced, published } = this.#state();
    if (this.syncing || started < after || synced < started || cursor !== null) {
      if (started < after && cursor === null && !this.syncing) await this.schedule(0);
      return new Response(null, { status: 202, headers });
    }
    const version = this.env.CF_VERSION_METADATA?.id;
    if (!version) return new Response(null, { status: 503, headers });
    try {
      const slot = published === 0 ? 0 : 1;
      const account = await fingerprint(this.sql, `ids${slot}`);
      const search = await fingerprint(this.sql, `tracks${slot}`);
      const body = JSON.stringify({ account, search });
      const mac = await catalogueReceiptMac(key, signed.nonce, version, body);
      const current = this.#state();
      if (current.synced !== synced || current.started !== started || current.published !== published
        || Date.now() - after > COVERAGE_WINDOW) return new Response(null, { status: 202, headers });
      return new Response(body, {
        headers: { ...headers, "content-type": "application/json", "x-music-version-id": version, "x-music-receipt-mac": mac },
      });
    } catch {
      return new Response(null, { status: 503, headers });
    }
  }

  async alarm() {
    if (this.syncing) return;
    this.syncing = true;
    try {
      await this.#refresh();
    } finally {
      this.syncing = false;
    }
  }

  async #refresh() {
    const { cursor: pending, published, synced, alerted, started } = this.#state();
    // An older Worker can continue a refresh without populating the artist index.
    const indexed = this.sql.exec<{ artists: string | null; traits: string | null }>(
      `SELECT (SELECT cursor FROM artist_state WHERE id = 1) AS artists,
              (SELECT cursor FROM similar_state WHERE id = 1) AS traits`).one();
    // Resume only a well-formed cursor that the last committed page recorded in every index.
    const cursor = pending !== null && pending === indexed.artists && pending === indexed.traits && CURSOR.test(pending)
      && this.sql.exec("SELECT 1 FROM cursors WHERE cursor = ?", pending).toArray().length ? pending : null;
    const slot = published === 0 ? 1 : 0;
    await this.schedule(RETRY);
    try {
      if (cursor === null) this.sql.exec("UPDATE state SET started = ? WHERE id = 1", Date.now());
      const { rows, next } = await page(this.env, cursor);
      this.ctx.storage.transactionSync(() => {
        if (cursor === null) {
          this.sql.exec(`DELETE FROM tracks${slot}; DELETE FROM ids${slot}; DELETE FROM cursors`);
          for (const table of ["artists", "release_groups", "labels"]) this.sql.exec(`DELETE FROM ${table} WHERE slot = ?`, slot);
        }
        if (next !== null) {
          const { rowid } = this.sql.exec<{ rowid: number }>("INSERT INTO cursors VALUES (?) RETURNING rowid", next).one();
          if (rowid >= MAX_CATALOGUE_PAGES) throw Error("catalogue page limit exceeded");
        }
        for (const { columns: row, group, labels } of rows) {
          const fresh = this.sql.exec(`INSERT OR IGNORE INTO ids${slot} VALUES (?) RETURNING mbid`, row[0]!).toArray();
          if (fresh.length) {
            this.sql.exec(`INSERT INTO tracks${slot} VALUES (?, ?, ?, ?, ?, ?, ?)`, ...row);
            if (row[2]) this.sql.exec("INSERT INTO artists VALUES (?, ?, ?)", slot, row[0]!, row[2]);
            if (group) this.sql.exec("INSERT INTO release_groups VALUES (?, ?, ?)", slot, row[0]!, group);
            for (const [kind, label] of labels) this.sql.exec("INSERT INTO labels VALUES (?, ?, ?, ?)", slot, row[0]!, kind!, label!);
          }
        }
        if (next === null) {
          const now = Date.now();
          this.sql.exec("UPDATE state SET published = ?, synced = ?, cursor = NULL", slot, now);
          this.sql.exec("UPDATE artist_state SET synced = ? WHERE id = 1", now);
          this.sql.exec("UPDATE similar_state SET synced = ? WHERE id = 1", now);
        } else {
          this.sql.exec("UPDATE state SET cursor = ?", next);
          this.sql.exec("UPDATE artist_state SET cursor = ? WHERE id = 1", next);
          this.sql.exec("UPDATE similar_state SET cursor = ? WHERE id = 1", next);
        }
      });
      await this.schedule(next === null ? 6 * HOUR : 1);
    } catch (error) {
      // The staged pages and their cursor survive an outage, but a scan stuck for
      // a day starts over in case the cursor itself fails. The published slot is untouched either way.
      if (!(error instanceof Transient) || Date.now() - started >= 24 * HOUR) this.sql.exec("UPDATE state SET cursor = NULL");
      const now = Date.now();
      if (now - synced >= 24 * HOUR && now - alerted >= 6 * HOUR) {
        this.sql.exec("UPDATE state SET alerted = ?", now);
        console.warn("Music catalogue has no successful refresh in 24 hours");
        await notifyOps(this.env, "music_catalogue_stale");
      }
    }
  }
}
