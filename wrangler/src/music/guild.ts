import { DurableObject } from "cloudflare:workers";
import type { MusicBot } from "./bot.ts";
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
  /** Active identities 1..K (K <= 3); anything else is an empty pool. */
  MUSIC_POOL_SIZE?: string;
  /** Seconds the staging qualification loops its fixture instead of playing it once; set only by deploy-music-staging. */
  MUSIC_SOAK_SECONDS?: string;
  /** The one guild this deployment serves; the pool's credentials never span guilds. */
  MUSIC_GUILD_ID?: string;
  /** two-bot's control key; its signed `/internal/settings` changes land here. */
  MUSIC_CONTROL_HMAC?: string;
  TWO_BOT?: Fetcher;
  MUSIC_PLACEHOLDER_IMAGE_URL?: string;
  [token: `MUSIC_BOT_TOKEN_${number}`]: string | undefined;
  /** Each identity's application public key (hex), for its Interactions Endpoint. */
  [key: `MUSIC_BOT_PUBKEY_${number}`]: string | undefined;
  [app: `MUSIC_BOT_APP_${number}`]: string | undefined;
}

type Slot = { identity: number; epoch: number; channel: string | null; expires: number | null; stopping: number };
type AutoplayTurn = { identity: number; epoch: number; attempt: string; expires: number };
/** A player's save. `due` and `ended` are set once its lease is over and a replacement is wanted. */
type Resume = { identity: number; epoch: number; channel: string; state: string; ended: number };
// Lets Discord see the old player leave before the next one joins.
export const RESUME_SETTLE_MS = 3_000;
const RESUME_RETRY_MS = 10_000;
// A save this old when its lease ends, or a restore not done this long after, is dropped.
export const RESUME_STALE_MS = 3 * 60_000;
// A restored player that dies this soon is not restored again.
const RESUME_AGAIN_MS = 60_000;
const RESUME_ATTEMPT_MS = 30_000;
const RESTORE_WAIT_MS = 10_000;
const ENQUEUE_RESERVE_MS = 20_000;
export const AUTOPLAY_TURN_MS = 5_000;
const RESERVE = "/internal/autoplay/reserve";
type Card = {
  marker: string; identity: number; epoch: number; channel: string; started: number; begun: number | null; state: "unresolved" | "created" | "failed";
  message: string | null; ended: number; failures: number; cursor: string | null; scan: number | null; alerted: number; proofs: number;
};

/** A cleanup failure with a fixed reason code, safe to log; a 429 carries its Retry-After in ms (0 when malformed). */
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
// A Retry-After longer than this is malformed: the existing backoff applies instead.
const MAX_RETRY_AFTER_S = 24 * 60 * 60;
/** Discord's Retry-After as ms: decimal seconds, positive and at most a day; otherwise undefined. */
export function retryAfterMs(header: string | null): number | undefined {
  if (header === null || !/^\d{1,6}(?:\.\d{1,3})?$/.test(header)) return undefined;
  const seconds = Number(header);
  return seconds > 0 && seconds <= MAX_RETRY_AFTER_S ? Math.ceil(seconds * 1000) : undefined;
}
/** Fails `<label>_429` with Discord's valid Retry-After, or 0 so the existing backoff applies. Consumes the body. */
async function rateLimited(label: string, response: Response): Promise<never> {
  await response.body?.cancel();
  throw new CleanupError(`${label}_429`, retryAfterMs(response.headers.get("retry-after")) ?? 0);
}
export const SETTINGS_ROUTE = "/internal/settings/v2";
export const LEGACY_SETTINGS = "/internal/settings";
type AutoplayMode = "off" | "similar" | "radio";
type ActiveAutoplay = Exclude<AutoplayMode, "off">;
// Preserve the two legacy switch values. Older Workers also read 2 as disabled.
const AUTOPLAY_SETTING = { off: 0, radio: 1, similar: 2 } as const;
export type MusicSettings = {
  stay_247: boolean; pause_when_empty: boolean; autoplay_mode: AutoplayMode; accent: "cover" | "off"; small_art: boolean;
};

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;
// Discord finishes or abandons a create long before this; a later empty scan proves absence.
export const SETTLED_MS = HOUR;
// Ended cards cleaned per alarm; the rest stay due for the next one.
const CLEANUPS_PER_ALARM = 10;
// A session makes one card (a few if creates fail); past these, no card is begun.
const CARDS_PER_LEASE = 4;
const CARD_RECORDS = 256;
const ADMINISTRATOR = 1n << 3n;
const MANAGE_GUILD = 1n << 5n;
const VIEW_CHANNEL = 1n << 10n;
const READ_MESSAGE_HISTORY = 1n << 16n;
const DISCORD_EPOCH = 1_420_070_400_000n;
// music-core card_message.rs: same-nonce retries must stay in this window.
const NONCE_TRUST_MS = 2 * MINUTE;
// A stop claim older than this was abandoned by a reset and is retried. A failed
// stop backdates its claim so the next attempt, from any caller, waits a minute.
const STOP_CLAIM_MS = 2 * MINUTE;
// An unanswered stop is a failed stop.
const STOP_TIMEOUT_MS = 30_000;
export const LEASE_MS = 90_000; // music-core lease.rs; heartbeats renew every 30 s.
const RECORDING = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const PAGE_SIZE = 5;
// Ephemeral refusals for a card press.
export const ENDED = "This player has ended.";
export const STALE = "This card is out of date. Use the newest one.";
export const notListening = (channel: string) => `TWO Music is being used in <#${channel}>, please join to use commands.`;
export const UNAVAILABLE = "The player couldn't take that right now. Try again.";
const HISTORY_OFF = "History isn't turned on for this server yet.";
const DJ_ONLY = "Only a DJ, server manager, or sole listener can manage the queue.";
export const NOT_IN_VOICE = "Please join a voice channel first.";
export const STAFF_ONLY = "Autoplay is a server setting: only server staff can turn it on.";
const BUSY = "Every music player is in use right now.";
// An ended card keeps its buttons this long, or until a new card starts in its channel.
export const ENDED_CARD_MS = 10 * 60_000;
// A press is answered within the interaction's background window, cold start included.
const ENDED_PRESS_MS = 25_000;

export function poolSize(env: MusicEnv): number {
  return /^[0-3]$/.test(env.MUSIC_POOL_SIZE ?? "") ? Number(env.MUSIC_POOL_SIZE) : 0;
}

/** A guild then one setting, byte for byte as two-bot writes it: no repeated or escaped key. */
function settingsChange(body: Uint8Array, legacy: boolean): ({ guild_id: string } & Partial<MusicSettings>) | undefined {
  try {
    const text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(body); // a BOM stays and fails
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
  } catch { /* malformed */ }
}

/** The first snowflake at or after `time`. */
function snowflakeAt(time: number): string {
  return String((BigInt(Math.max(time, Number(DISCORD_EPOCH))) - DISCORD_EPOCH) << 22n);
}

// A card button's custom_id, as `Control::parse` in music-core card_message.rs accepts it.
const CONTROL = /^twm:([a-z0-9]{20}):(\d{1,20}):(?:previous|play|pause|skip|stop|queue|queue_prev|queue_next|queue_last|queue_first|history|reverse_queue|clear_queue|clear_history|shuffle|loop_off|loop_track|loop_queue|seek_back|seek_forward|browse|settings|restore|autoplay|join)$/;
const MAX_REVISION = 2n ** 64n - 1n; // a u64

/** True when a component tree has a card button (type 2) for `marker`. */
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

/** Distinct from any JSON body, including `null`, so only Discord's own answer can prove a target gone. */
const GONE = Symbol("gone");
// Discord JSON error codes that prove a target no longer exists.
const UNKNOWN_CHANNEL = 10003;
const UNKNOWN_MESSAGE = 10008;

/** True for a 404 whose Discord error code is one of `codes`. Consumes or cancels the body. */
async function gone(response: Response, ...codes: number[]): Promise<boolean> {
  if (response.status !== 404 || !codes.length) {
    await response.body?.cancel();
    return false;
  }
  try {
    const { code } = await response.json() as { code?: unknown }; // unbounded-read-ok: a Discord API 404 error body, expires 2027-06-30
    return typeof code === "number" && codes.includes(code);
  } catch {
    return false;
  }
}

/** Retry delay after `failures` cleanup failures: doubling from 2 min to 4 h, then daily once 24 h have passed. */
export function retryDelay(failures: number, sinceEnd: number): number {
  return sinceEnd >= DAY ? DAY : Math.min(MINUTE * 2 ** Math.min(failures, 10), 4 * HOUR);
}

/**
 * One per guild: the single writer for bot-identity leases and epochs, card
 * cleanup records, the guild's music settings and players' saved queues. The
 * saves are the only member data here (requester IDs), for minutes at most. An
 * identity is reassigned only after its old container's exit is confirmed.
 */
export class GuildMusic extends DurableObject<MusicEnv> {
  protected readonly sql = this.ctx.storage.sql;
  readonly #cardWrites = new Set<string>();
  readonly #lyricViews = new Set<string>();
  readonly #scrobbler: Scrobbler;
  #historyTail: Promise<unknown> = Promise.resolve();
  #switchWriters = 0;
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
      // Interaction IDs already handled, kept while their signature could still be accepted.
      "CREATE TABLE IF NOT EXISTS presses (id TEXT PRIMARY KEY, expires INTEGER NOT NULL)", "CREATE INDEX IF NOT EXISTS presses_expires ON presses (expires)",
      // One row per session card: routing, create state and scan cursor only.
      `CREATE TABLE IF NOT EXISTS cards (marker TEXT PRIMARY KEY, identity INTEGER NOT NULL, epoch INTEGER NOT NULL,
        channel TEXT NOT NULL, started INTEGER NOT NULL, begun INTEGER, state TEXT NOT NULL, message TEXT, ended INTEGER, due INTEGER,
        failures INTEGER NOT NULL DEFAULT 0, cursor TEXT, scan INTEGER, alerted INTEGER NOT NULL DEFAULT 0, proofs INTEGER NOT NULL DEFAULT 0)`,
      "CREATE TABLE IF NOT EXISTS settings (id INTEGER PRIMARY KEY, autoplay INTEGER NOT NULL, accent TEXT NOT NULL)",
      "INSERT OR IGNORE INTO settings (id, autoplay, accent) VALUES (1, 0, 'cover')",
      "CREATE TABLE IF NOT EXISTS autoplay_turn (id INTEGER PRIMARY KEY, identity INTEGER NOT NULL, epoch INTEGER NOT NULL, attempt TEXT NOT NULL, expires INTEGER NOT NULL)",
      // The retired daily live-play count.
      "DROP TABLE IF EXISTS live_plays",
      `CREATE TABLE IF NOT EXISTS resume (identity INTEGER NOT NULL, epoch INTEGER NOT NULL, channel TEXT NOT NULL, state TEXT,
        saved INTEGER NOT NULL, interrupted INTEGER, ended INTEGER, due INTEGER, restored INTEGER, PRIMARY KEY (identity, epoch))`,
    ]) this.sql.exec(ddl);
    if (!this.#rows("SELECT name FROM pragma_table_info('settings') WHERE name = 'revision'").length) {
      this.sql.exec("ALTER TABLE settings ADD COLUMN revision INTEGER NOT NULL DEFAULT 0");
    }
    for (const [column, value] of [["stay_247", 0], ["pause_when_empty", 1], ["small_art", 1]] as const) {
      if (!this.#rows("SELECT name FROM pragma_table_info('settings') WHERE name = ?", column).length) {
        this.sql.exec(`ALTER TABLE settings ADD COLUMN ${column} INTEGER NOT NULL DEFAULT ${value}`);
      }
    }
    // Card tables from earlier revisions gain later columns in place.
    for (const [column, type] of [["begun", "INTEGER"], ["proofs", "INTEGER NOT NULL DEFAULT 0"], ["restore", "TEXT"]] as const) {
      if (!this.#rows("SELECT name FROM pragma_table_info('cards') WHERE name = ?", column).length) {
        this.sql.exec(`ALTER TABLE cards ADD COLUMN ${column} ${type}`);
      }
    }
  }

  #rows<T>(query: string, ...args: (string | number | null)[]): T[] {
    return this.sql.exec(query, ...args).toArray() as T[];
  }

  /** Pins this object to the deployment's one guild. */
  #bind(guild: string) {
    // This object must be the guild's named one, so one pool has exactly one allocator.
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

  /** The identity already in `channel`, else a free one. An expired holder is stopped and confirmed first. */
  async lease(guild: string, channel: string): Promise<{ identity: number; epoch: number } | { busy: string[] }> {
    this.#bind(guild);
    if (!SNOWFLAKE.test(channel)) throw RangeError("invalid channel");
    const pool = poolSize(this.env);
    for (let identity = 1; identity <= pool; identity++) this.sql.exec("INSERT OR IGNORE INTO slots VALUES (?, 0, NULL, NULL, 0)", identity);
    const now = Date.now();
    // Every held slot counts, including identities a smaller pool no longer grants.
    const slots = this.#rows<Slot>("SELECT * FROM slots ORDER BY identity");
    // A channel keeps its identity until that container's exit is confirmed: an
    // expired or stopping holder is reaped first, never joined by a spare.
    const same = slots.find((slot) => slot.channel === channel);
    if (same && same.expires! > now && same.stopping === 0) {
      return same.identity <= pool ? { identity: same.identity, epoch: same.epoch } : this.#busy(); // draining
    }
    const grantable = slots.filter((slot) => slot.identity <= pool && slot !== same);
    const candidates = [...(same ? [same] : []),
      ...grantable.filter((slot) => slot.expires === null && slot.stopping === 0),
      ...grantable.filter((slot) => slot.expires !== null && slot.expires <= now && slot.stopping <= now - STOP_CLAIM_MS),
    ];
    for (const slot of candidates) {
      if (slot.expires !== null && !await this.#reap(slot)) {
        if (slot === same) break;
        continue;
      }
      // Another request may have reserved this channel while a stop was confirmed.
      const held = this.#held(channel, pool);
      if (held) return held;
      if (slot.identity > pool) continue; // a retired identity is reaped, never reassigned
      // Conditional on the slot still being vacant after any await above.
      const [taken] = this.#rows<Slot>(
        "UPDATE slots SET epoch = epoch + 1, channel = ?, expires = ? WHERE identity = ? AND epoch = ? AND expires IS NULL AND stopping = 0 RETURNING *",
        channel, Date.now() + LEASE_MS, slot.identity, slot.epoch,
      );
      if (taken) {
        await this.#arm();
        return { identity: taken.identity, epoch: taken.epoch };
      }
    }
    await this.#arm(); // a failed stop above needs its retry armed
    return this.#held(channel, pool) ?? this.#busy();
  }

  /** Any reservation of `channel`: its live grant, or busy while it awaits exit or drains. */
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

  /** Heartbeat renewal. False means the caller is stale and must exit. */
  async renew(identity: number, epoch: number): Promise<boolean> {
    const now = Date.now();
    // Identities removed from the pool are refused so their containers drain.
    const renewed = this.#rows("UPDATE slots SET expires = ? WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires > ? AND identity <= ? RETURNING identity",
      now + LEASE_MS, identity, epoch, now, poolSize(this.env)).length === 1;
    if (renewed) await this.#arm();
    return renewed;
  }

  /** Trusted MusicBot callback: the identity's container exit is already confirmed. */
  async release(identity: number, epoch: number): Promise<void> {
    const turn = this.#autoplayTurn();
    if (turn?.identity === identity && turn.epoch === epoch) await this.#waitForTurn(turn);
    this.#ended(identity, epoch);
    await this.#arm();
  }

  /** Vacates the slot and queues its session's cards for deletion in the same synchronous step. */
  #ended(identity: number, epoch: number) {
    const now = Date.now();
    this.sql.exec("UPDATE slots SET channel = NULL, expires = NULL, stopping = 0 WHERE identity = ? AND epoch = ?", identity, epoch);
    // Only an interrupted player's save is restored, so a lost goodbye never brings a session back. A drain restores nothing.
    this.sql.exec(`UPDATE resume SET ended = ?, due = ? WHERE identity = ? AND epoch = ? AND due IS NULL AND state IS NOT NULL AND interrupted = 1
      AND saved > ? AND coalesce(restored, 0) <= ? AND identity <= ?`,
      now, now + RESUME_SETTLE_MS, identity, epoch, now - RESUME_STALE_MS, now - RESUME_AGAIN_MS, poolSize(this.env));
    this.sql.exec("DELETE FROM resume WHERE identity = ? AND epoch = ? AND due IS NULL", identity, epoch);
    this.sql.exec("UPDATE cards SET ended = ?, due = CASE WHEN restore IS NULL THEN ? ELSE ? END WHERE identity = ? AND epoch = ? AND ended IS NULL",
      now, now, now + ENDED_CARD_MS, identity, epoch);
  }

  /** A live player's latest save; null when it has no song to bring back. */
  async saveResume(identity: number, epoch: number, state: string | null): Promise<void> {
    const now = Date.now();
    const [slot] = this.#rows<Slot>("SELECT * FROM slots WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires > ? AND identity <= ?",
      identity, epoch, now, poolSize(this.env));
    if (!slot) return;
    this.sql.exec(`INSERT INTO resume (identity, epoch, channel, state, saved) VALUES (?, ?, ?, ?, ?)
      ON CONFLICT (identity, epoch) DO UPDATE SET state = excluded.state, saved = excluded.saved WHERE due IS NULL`,
      identity, epoch, slot.channel, state, now);
  }

  /** The player was replaced or died: its save comes back once the lease ends. */
  async interruptResume(identity: number, epoch: number): Promise<void> {
    this.sql.exec("UPDATE resume SET interrupted = 1 WHERE identity = ? AND epoch = ?", identity, epoch);
  }

  /** The session ended on its own terms: nothing in its channel comes back. */
  async endResume(identity: number, epoch: number): Promise<void> {
    this.sql.exec("DELETE FROM resume WHERE channel = (SELECT channel FROM slots WHERE identity = ? AND epoch = ?)", identity, epoch);
  }

  /** Forgets the channel's saves; true if a replacement was still waiting. */
  #cancelResume(channel: string): boolean {
    return this.#rows<{ due: number | null }>("DELETE FROM resume WHERE channel = ? RETURNING due", channel)
      .some((row) => row.due !== null);
  }

  #waiting(channel: string): Resume | undefined {
    return this.#rows<Resume>("SELECT * FROM resume WHERE channel = ? AND due IS NOT NULL ORDER BY ended", channel)[0];
  }

  /** Lets a queue that is coming back go first, without outwaiting the member's own request. */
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

  /** One attempt at a time per save; a failed one stays due and is retried. */
  #restore(row: Resume): Promise<void> {
    const id = `${row.identity}:${row.epoch}`;
    let attempt = this.#restoring.get(id);
    if (!attempt) {
      // Claimed before any network wait, so a reset mid-attempt still retries.
      this.sql.exec("UPDATE resume SET due = ? WHERE identity = ? AND epoch = ?", Date.now() + RESUME_RETRY_MS, row.identity, row.epoch);
      attempt = this.#tryRestore(row).catch(() => {}).finally(() => this.#restoring.delete(id));
      this.#restoring.set(id, attempt);
    }
    return attempt;
  }

  async #tryRestore({ identity, epoch, channel, state, ended }: Resume): Promise<void> {
    const guild = this.env.MUSIC_GUILD_ID!;
    const forget = () => this.sql.exec("DELETE FROM resume WHERE identity = ? AND epoch = ?", identity, epoch);
    const waiting = () => this.#rows("SELECT identity FROM resume WHERE identity = ? AND epoch = ?", identity, epoch).length === 1;
    if (!poolSize(this.env)) return void forget();
    const presence = await humansPresent(this.env, guild, channel);
    if (presence === "empty") return void forget();
    // Unverifiable while two-bot restarts too: wait for a real answer.
    if (presence !== "occupied" || !waiting()) return;
    const grant = await this.lease(guild, channel);
    if ("busy" in grant) return;
    const status = waiting()
      ? await this.#bot(grant.identity).restore({ guild, channel, ...grant }, state, Date.now() + RESUME_ATTEMPT_MS) : 409;
    // A member stopped the music meanwhile, or the player already stopped.
    if (!waiting() || status === 410) {
      forget();
      if (await this.#bot(grant.identity).stopAndConfirm(grant.epoch)) await this.release(grant.identity, grant.epoch);
      return;
    }
    // An older image after a rollback never takes the save. The player stays: a member may have queued on it.
    if (status === 400 || status === 404) return void forget();
    if (status !== 204) return;
    forget();
    const now = Date.now();
    this.sql.exec(`INSERT INTO resume (identity, epoch, channel, saved, restored) VALUES (?, ?, ?, ?, ?)
      ON CONFLICT (identity, epoch) DO UPDATE SET restored = excluded.restored`, grant.identity, grant.epoch, channel, now, now);
    await this.#retireEndedCard(channel);
    console.log(JSON.stringify({ event: "music_session_restored", after_ms: now - ended }));
  }

  /** A new session replaces the channel's ended card, which is deleted on the next alarm. */
  async #retireEndedCard(channel: string) {
    if (this.#rows("UPDATE cards SET restore = NULL, due = ? WHERE channel = ? AND restore IS NOT NULL AND ended IS NOT NULL RETURNING marker",
      Date.now(), channel).length) await this.#arm();
  }

  /**
   * Durably records a card create before it is sent; `marker` is also its nonce.
   * False means the lease is not live and the card must not be created.
   */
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
    // `started` is the first begin, where a history scan starts; `begun` is the latest, which a create may follow.
    this.sql.exec(`INSERT INTO cards (marker, identity, epoch, channel, started, begun, state) VALUES (?, ?, ?, ?, ?, ?, 'unresolved')
      ON CONFLICT (marker) DO UPDATE SET begun = excluded.begun
      WHERE identity = excluded.identity AND epoch = excluded.epoch AND state = 'unresolved' AND ended IS NULL`,
      marker, identity, epoch, slot.channel, now, now);
    // A retried begin for the same session's pending card is accepted; another session's marker is not.
    return this.#rows("SELECT marker FROM cards WHERE marker = ? AND identity = ? AND epoch = ? AND state = 'unresolved' AND ended IS NULL",
      marker, identity, epoch).length === 1;
  }

  /** The create's outcome: its message ID, or null when Discord definitively refused it. */
  async cardSettled(identity: number, epoch: number, marker: string, message: string | null): Promise<void> {
    if (message !== null && !SNOWFLAKE.test(message)) throw RangeError("invalid message");
    this.sql.exec("UPDATE cards SET state = ?, message = ? WHERE marker = ? AND identity = ? AND epoch = ? AND state = 'unresolved' AND ended IS NULL",
      message === null ? "failed" : "created", message, marker, identity, epoch);
  }

  /** Called by MusicBot after it verifies the launch key and marker. */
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
      // Only a delivered ended card keeps its record past the session.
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
        // An earlier attempt may still land. Keep the cleanup record unresolved even with an edit target.
        this.sql.exec("UPDATE cards SET message = ? WHERE marker = ? AND identity = ? AND epoch = ? AND ended IS NULL",
          created.id, marker, identity, epoch);
      }
      return { status: 204 };
    } catch {
      return { status: 502 };
    } finally {
      this.#cardWrites.delete(marker);
    }
  }

  /**
   * A verified card press: the identity's live session must own the card's channel and the
   * clicker must be in that voice channel now. The container checks the card revision.
   */
  async press(press: Press): Promise<PressResult> {
    const now = Date.now();
    if (!this.#claimPress(press, now)) return null;
    const button = control(press.customId);
    const marker = button?.marker, message = press.message;
    // The Seek Controls panel is its own message, so its buttons follow the live card by marker.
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
    // The lease may have expired or begun stopping during the lookup.
    const current = live(slot.epoch);
    if (!current) return ENDED;
    if (!onCard(current.card_message)) return STALE;
    const { action } = button, { guild, channel, identity, user } = press, { epoch } = slot;
    const managing = action === "reverse_queue" || action === "clear_queue" || action === "clear_history";
    const history = () => this.#openHistory(press, epoch, current.expires!, isLiveCard);
    if (action === "history") return history();
    if (!managing) {
      const result = await this.#bot(identity).press(epoch, press, Math.min(press.until, current.expires!));
      // PageUp on the queue's first page opens History, which needs the songs; without History it stays put.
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
      if (action !== "clear_history") return null; // the card shows the new queue by itself
      this.sql.exec("INSERT OR REPLACE INTO history_clear VALUES (1, ?)", cutoff);
      await this.#bot(identity).press(epoch, press, expires); // so an open History view empties; the clear already committed
      return null;
    };
    return action === "clear_history" ? this.#historyChange(mutate) : mutate();
  }

  /** Hands the history songs to the card, which keeps them while its History view is open. */
  async #openHistory(press: Press, epoch: number, leaseEnds: number, isLiveCard: (epoch: number) => boolean): Promise<PressResult> {
    const expires = Math.min(press.until, leaseEnds, Date.now() + 8_000);
    if (expires <= Date.now()) return ENDED;
    const songs = await historySongs(this.env, press.guild, AbortSignal.timeout(expires - Date.now()));
    if (!isLiveCard(epoch)) return ENDED;
    return songs ? this.#bot(press.identity).press(epoch, press, expires, songs) : UNAVAILABLE;
  }

  /** The presser's voice channel, null when in none, undefined when Discord cannot say. */
  async #voiceChannel(token: string, press: Press, now: number): Promise<string | null | undefined> {
    // Fresh from Discord with this identity's own token, never a cache (plan §4.1).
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

  /** An ended card's button: starts a player in the presser's voice channel, with the same rules as the commands. */
  async #endedPress(press: Press, marker: string, action: "restore" | "autoplay" | "join"): Promise<PressResult> {
    const kept = () => this.#rows<{ restore: string }>(
      `SELECT restore FROM cards WHERE marker = ? AND identity = ? AND channel = ? AND message = ?
        AND ended IS NOT NULL AND restore IS NOT NULL`, marker, press.identity, press.channel, press.message)[0];
    const token = this.env[`MUSIC_BOT_TOKEN_${press.identity}`];
    if (!kept()) return ENDED;
    if (!token || !poolSize(this.env) || !nntuneContainerEnv(this.env).NNTUNE_API_KEY) return UNAVAILABLE;
    const now = Date.now();
    const channel = await this.#voiceChannel(token, press, now);
    if (channel === undefined) return UNAVAILABLE;
    if (channel === null) return NOT_IN_VOICE;
    // `/music autoplay` is Manage Server only.
    if (action === "autoplay" && !(BigInt(press.permissions) & (ADMINISTRATOR | MANAGE_GUILD))) return STAFF_ONLY;
    // The queue already coming back is what Restore Queue would add a second time.
    if (action === "restore" && this.#waiting(channel)) {
      await this.#restoreFirst(channel, Math.min(press.until, now + RESTORE_WAIT_MS));
      // Still due, or back (which retired this card). A dropped save leaves the card to restore from.
      if (this.#waiting(channel) || !kept()) return { message: `Bringing the queue back in <#${channel}>.` };
    }
    // Claimed in one synchronous step, so a second press cannot start it twice.
    const card = kept();
    if (!card) return ENDED;
    this.sql.exec("UPDATE cards SET restore = NULL WHERE marker = ?", marker);
    let done: string | undefined;
    let refusal = UNAVAILABLE;
    try {
      await this.#restoreFirst(channel, Math.min(press.until, Date.now() + RESTORE_WAIT_MS));
      const grant = await this.lease(press.guild, channel);
      if ("busy" in grant) refusal = BUSY;
      else {
        // Before the join, so the new player's first radio pick sees it.
        if (action === "autoplay") await this.updateSettings(press.guild, { autoplay_mode: "radio" });
        const room = { guild: press.guild, channel, ...grant }, expires = Date.now() + ENDED_PRESS_MS;
        const bot = this.#bot(grant.identity);
        if (action !== "restore") {
          if (await bot.join(room, press.user, expires) === 204) {
            done = action === "join" ? `Joined <#${channel}>. Add a song with \`/music play\`.`
              : `Autoplay is on: playing members' favorites in <#${channel}>.`;
          }
        } else {
          let added = 0;
          for (const [recording, duration] of JSON.parse(card.restore) as Restore) {
            const result = await bot.enqueue(room, press.user, recording, duration, expires);
            if (result === 204) added++;
            else if (result !== "already_queued") break;
          }
          if (added) done = `Restored ${added === 1 ? "1 song" : `${added} songs`} in <#${channel}>.`;
        }
      }
    } catch { /* RPC errors can echo input; the generic refusal stands */ }
    // A used card is deleted; a failed press keeps its buttons for another try.
    if (done) this.sql.exec("UPDATE cards SET due = ? WHERE marker = ?", Date.now(), marker);
    else this.sql.exec("UPDATE cards SET restore = ? WHERE marker = ?", card.restore, marker);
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
    // Keep each claim until Discord's signature expires.
    return now < press.until && this.#rows("INSERT INTO presses VALUES (?, ?) ON CONFLICT DO NOTHING RETURNING id", press.id, press.until).length === 1;
  }

  /** Report the initial ephemeral edit to the HTTP caller while the live view continues here. */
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
    // A string is a refusal as plain text in an embed; `Shown` is the container panel.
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
    // A playback failure before the first edit makes the fallback the initial delivery.
    // Later fallbacks preserve the first result already reported to the caller.
    // A refusal shown to the member names the request that logged it.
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
      // The header, the label and slack share the message's 4,000 units with the lyrics.
      const limit = PANEL_TEXT_UNITS - (press.look?.header?.length ?? 0) - 32;
      if (!press.customId.endsWith(":synced_lyrics")) return void await showLyrics(position, load, edit, limit);
      await followLyrics(position, load, async () => {
        const [live] = this.#rows<Slot>("SELECT * FROM slots WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires > ? AND identity <= ?",
          identity, room.epoch, Date.now(), poolSize(this.env));
        return live ? readPosition(await bot.lyricPosition(room, Math.min(live.expires!, Date.now() + 2_500))) : null;
      }, edit, press.until + 9 * MINUTE, limit); // End one minute before Discord's 15-minute token expiry.
    })().catch(fallback).finally(() => {
      settleInitial(undefined);
      this.#lyricViews.delete(key);
    }));
    return first;
  }

  /** Every player holds another channel's live lease, so this channel cannot get one. */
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
    // A bot from before the cap was removed still sends live_limit; it is accepted and ignored.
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
      let duration: number | undefined;
      let fetching: LiveHint | undefined;
      if (live) {
        // NNTune charges the request, so a full pool is answered before it is made.
        if (this.#poolFull(pool, channel)) return Response.json({ kind: "pool_busy" }, { headers });
        // The relay strips 4xx bodies, so a miss or a spent allowance answers as 200 kinds.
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
      // A song asked for while the channel's queue is coming back goes behind it, if there is time left to queue it.
      await this.#restoreFirst(channel, expires - ENQUEUE_RESERVE_MS);
      if (expires <= Date.now()) return reply(408);
      const grant = await this.lease(guild, channel);
      if ("busy" in grant) {
        // Confirm capacity after allocation: expired, stopping and draining leases can also deny a grant.
        // The relay strips 4xx bodies. Only 204 acknowledges an enqueue.
        if (this.#poolFull(pool, channel) && expires > Date.now()) return Response.json({ kind: "pool_busy" }, { headers });
        return reply(409);
      }
      const [slot] = this.#rows<Slot>("SELECT * FROM slots WHERE identity = ? AND channel = ? AND epoch = ? AND expires > ? AND stopping = 0",
        grant.identity, channel, grant.epoch, Date.now());
      if (!slot) return reply(409);
      const result = await this.#bot(grant.identity).enqueue({ guild, channel, ...grant }, member, recording, duration,
        Math.min(expires, slot.expires!), play_next, requested_at_ms, fetching);
      if (result === 204 && fetching) return Response.json({ kind: "live_started" }, { headers });
      return result === "already_queued" ? Response.json({ kind: result }, { headers }) : reply(result);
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
      // A stop while the queue is coming back keeps it from coming back.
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
      const visible = await visibleRequesters(this.env, guild, opened_ms, ids.flatMap((id) => id ?? []), expires);
      Object.assign(result, { songs: result.songs.map((row, i) => {
        const requester = ids[i];
        return requester && visible.has(requester) ? { ...row, requester } : row;
      }) });
    }
    const headers = { "cache-control": "no-store" };
    return Date.now() < expires ? Response.json(result, { headers }) : new Response(null, { status: 408, headers });
  }

  /**
   * two-bot's signed staff change, answered with the guild's settings.
   * two-bot checks Manage Server before it signs.
   */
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
      // two-bot refuses unknown fields: the Settings panel's own keys stay out of this reply.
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

  /** Clear a settled turn. An uncertain callback leaves the fence in place. */
  settleAutoplay(identity: number, epoch: number, attempt: string): void {
    this.sql.exec("DELETE FROM autoplay_turn WHERE identity = ? AND epoch = ? AND attempt = ?", identity, epoch, attempt);
  }

  #autoplayTurn(): AutoplayTurn | undefined {
    return this.#rows<AutoplayTurn>("SELECT identity, epoch, attempt, expires FROM autoplay_turn WHERE expires > ?", Date.now())[0];
  }

  async #waitForTurn(turn: AutoplayTurn) {
    await new Promise<void>((resolve) => setTimeout(resolve, Math.max(0, turn.expires - Date.now())));
  }

  /**
   * Flips one switch from its stored value (or sets it `to`) in a single call, so two presses at
   * once both count; a press delivered twice acts once.
   */
  async toggleSetting(guild: string, setting: "stay_247" | "pause_when_empty" | "small_art", press: Pick<Press, "id" | "until">, to?: boolean): Promise<MusicSettings> {
    if (!this.#claimPress({ ...press, guild })) return this.settings();
    return this.updateSettings(guild, { [setting]: to ?? !(await this.settings())[setting] });
  }

  /** A staff change; two-bot checks Manage Server first. No actor is stored. */
  async updateSettings(guild: string, change: Partial<MusicSettings>): Promise<MusicSettings> {
    this.#bind(guild);
    const { autoplay_mode, pause_when_empty, small_art } = change;
    // As in Euphony, pausing when the channel empties keeps the player connected.
    const stay_247 = pause_when_empty === true ? true : change.stay_247;
    // The previous release's bot still sends `state` for this default. Remove it a release after.
    const accent = (change.accent as string | undefined) === "state" ? "cover" : change.accent;
    if (autoplay_mode !== undefined && autoplay_mode !== "off" && autoplay_mode !== "similar" && autoplay_mode !== "radio") throw RangeError("invalid autoplay");
    if (stay_247 !== undefined && typeof stay_247 !== "boolean") throw RangeError("invalid 24/7 mode");
    if (pause_when_empty !== undefined && typeof pause_when_empty !== "boolean") throw RangeError("invalid pause mode");
    if (small_art !== undefined && typeof small_art !== "boolean") throw RangeError("invalid art size");
    if (accent !== undefined && accent !== "cover" && accent !== "off") throw RangeError("invalid accent");
    const turn = autoplay_mode === undefined ? undefined : this.#autoplayTurn();
    if (turn) {
      this.#switchWriters++;
      try { await this.#waitForTurn(turn); } finally { this.#switchWriters--; }
    }
    if (autoplay_mode !== undefined && this.#autoplayTurn()) throw RangeError("another autoplay turn");
    const mode = autoplay_mode === undefined ? null : AUTOPLAY_SETTING[autoplay_mode];
    this.sql.exec(`UPDATE settings SET revision = revision + (autoplay IS NOT coalesce(?, autoplay)),
      autoplay = coalesce(?, autoplay), stay_247 = coalesce(?, stay_247),
      pause_when_empty = coalesce(?, pause_when_empty), accent = coalesce(?, accent), small_art = coalesce(?, small_art)`,
      mode, mode, stay_247 === undefined ? null : Number(stay_247),
      pause_when_empty === undefined ? null : Number(pause_when_empty), accent ?? null, small_art === undefined ? null : Number(small_art));
    if ([accent, small_art, stay_247, pause_when_empty].some((value) => value !== undefined)) {
      const live = this.#rows<{ identity: number; epoch: number }>("SELECT identity, epoch FROM slots WHERE stopping = 0 AND expires > ? AND identity <= ?",
        Date.now(), poolSize(this.env));
      // Not awaited: the reply must not wait on a slow player, and one that misses this catches up at its next heartbeat.
      for (const { identity, epoch } of live) void this.#bot(identity).refreshSettings(epoch).catch(() => {});
    }
    return this.settings();
  }

  /** Stop-and-confirm before the slot can be reassigned. `stopping` holds the claim time. */
  async #reap(slot: Slot): Promise<boolean> {
    const now = Date.now();
    if (this.#rows("UPDATE slots SET stopping = ? WHERE identity = ? AND epoch = ? AND expires <= ? AND stopping <= ? RETURNING identity",
      now, slot.identity, slot.epoch, now, now - STOP_CLAIM_MS).length !== 1) return false;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      stopped = await Promise.race([this.#bot(slot.identity).stopAndConfirm(slot.epoch),
        new Promise<boolean>((resolve) => { timer = setTimeout(() => resolve(false), STOP_TIMEOUT_MS); })]);
    } catch { /* retried after a minute */ } finally { clearTimeout(timer); }
    if (stopped) this.#ended(slot.identity, slot.epoch);
    else this.sql.exec("UPDATE slots SET stopping = ? WHERE identity = ? AND epoch = ? AND stopping = ?",
      Date.now() - STOP_CLAIM_MS + MINUTE, slot.identity, slot.epoch, now);
    return stopped;
  }

  /** Earliest pending work: a lease expiry, a stop retry, a card cleanup, a restore or a stale save. */
  #nextDue(_now: number): number {
    const { due } = this.sql.exec<{ due: number | null }>(
      `SELECT min(due) AS due FROM (SELECT min(CASE WHEN stopping > 0 THEN stopping + ? ELSE expires END) AS due FROM slots WHERE expires IS NOT NULL
        UNION ALL SELECT min(due) FROM cards WHERE ended IS NOT NULL
        UNION ALL SELECT min(coalesce(due, saved + ?)) FROM resume)`, STOP_CLAIM_MS, RESUME_STALE_MS).one();
    return due ?? Infinity;
  }

  /** Only ever moves the alarm earlier, so renewals cannot postpone a pending retry. */
  async #arm() {
    const now = Date.now();
    await this.#armAt(Math.max(this.#nextDue(now), now));
  }

  async #armAt(next: number) {
    const pending = await this.ctx.storage.getAlarm();
    if (next !== Infinity && (pending === null || next < pending)) await this.ctx.storage.setAlarm(next);
  }

  override async alarm() {
    // Both claim their work before any network wait; cards ended by these reaps run on the next alarm.
    const now = Date.now();
    await Promise.all([this.#reapExpired(now), this.#cleanCards(now), this.#restoreDue(now), this.#scrobbler.alarm()]);
    await this.#arm();
  }

  async #reapExpired(now: number) {
    // Each reap claims its slot synchronously; arm the fallback retry before awaiting any stop.
    const stops = this.#rows<Slot>("SELECT * FROM slots WHERE expires <= ? AND stopping <= ?", now, now - STOP_CLAIM_MS)
      .map((slot) => this.#reap(slot));
    await this.#arm();
    await Promise.all(stops);
  }

  /**
   * Deletes ended sessions' cards. Each card's next retry is claimed and armed
   * before any network wait, so a reset mid-cleanup still retries it.
   */
  async #cleanCards(now: number) {
    const cards = this.#rows<Card>("SELECT * FROM cards WHERE ended IS NOT NULL AND due <= ? ORDER BY due LIMIT ?", now, CLEANUPS_PER_ALARM);
    for (const card of cards) {
      this.sql.exec("UPDATE cards SET due = ? WHERE marker = ?", now + retryDelay(card.failures + 1, now - card.ended), card.marker);
    }
    await this.#arm();
    // A rate-limited identity waits out Discord's Retry-After before its next request.
    const limited = new Map<number, number>();
    for (const card of cards) {
      const until = limited.get(card.identity);
      if (until === undefined) {
        const limit = await this.#cleanCard(card, now);
        if (limit !== undefined) limited.set(card.identity, limit);
      } else this.sql.exec("UPDATE cards SET due = max(due, ?) WHERE marker = ?", until, card.marker);
    }
  }

  /**
   * Deletes the card by its verified ID, or every message from this identity's bot
   * user in the channel carrying the exact marker, scanning history from the
   * create boundary to the scan's start.
   */
  /** Returns when a rate-limited identity may next call Discord, or undefined if it was not rate limited. */
  async #cleanCard(card: Card, now: number): Promise<number | undefined> {
    const token = this.env[`MUSIC_BOT_TOKEN_${card.identity}`];
    try {
      if (!token) fail("unconfigured");
      const self = await this.#botUser(card.identity, token);
      const ours = (message: Record<string, unknown> | undefined) => !!message && (message.author as { id?: unknown } | undefined)?.id === self
        && message.channel_id === card.channel && SNOWFLAKE.test(String(message.id)) && carries(message.components, card.marker);
      const remove = async (id: string) => {
        const response = await discord(token, `/channels/${card.channel}/messages/${id}`, "DELETE");
        if (response.status === 204) return;
        // Already gone only on Discord's Unknown Message or Unknown Channel; any other 404 is retried.
        if (response.status === 429) await rateLimited("delete", response);
        if (!await gone(response, UNKNOWN_MESSAGE, UNKNOWN_CHANNEL)) fail(`delete_${response.status}`);
      };
      if (card.message) {
        const message = await this.#read(token, `/channels/${card.channel}/messages/${card.message}`, "message", UNKNOWN_MESSAGE, UNKNOWN_CHANNEL);
        if (message !== GONE && ours(message as Record<string, unknown>)) await remove(card.message);
        // Deleted, gone or not this card: never delete anything else. Forget the ID and
        // finish with a marker scan, which also finds a duplicate from a retried create.
        this.sql.exec("UPDATE cards SET message = NULL, due = ? WHERE marker = ?", now, card.marker);
        return;
      }
      const scan = card.cursor === null ? now : card.scan!;
      const after = card.cursor ?? snowflakeAt(card.started - MINUTE);
      // A pass counts only if the bot could read history before its first page and after its last:
      // without Read Message History, Discord answers with an empty page.
      const proven = async () => {
        const readable = await this.#canReadHistory(token, self, card.channel);
        if (readable === false) fail("history_unreadable");
        return readable === true;
      };
      // A deleted channel took its messages with it.
      if (card.cursor === null && !await proven()) return this.#retire(card.marker);
      const page = await this.#read(token, `/channels/${card.channel}/messages?limit=100&after=${after}`, "history", UNKNOWN_CHANNEL);
      if (page === GONE) return this.#retire(card.marker);
      if (!Array.isArray(page) || page.length > 100) fail("history_shape");
      const ids = page.map((message) => String(message?.id));
      // Every entry must be a whole message in this channel after the cursor, so a malformed page can
      // neither stall nor end the pass, nor hide a card by omitting its author or components.
      if (page.some((message, index) => !SNOWFLAKE.test(ids[index]!) || BigInt(ids[index]!) <= BigInt(after)
        || message?.channel_id !== card.channel || typeof message?.author?.id !== "string" || !SNOWFLAKE.test(message.author.id)
        || (message.author.id === self && !Array.isArray(message.components)))) fail("history_shape");
      // Delete every copy: a create retried past its nonce window can leave two.
      for (const message of page.filter(ours)) await remove(String(message.id));
      const cursor = ids.reduce((max, id) => (BigInt(id) > BigInt(max) ? id : max), after);
      // Messages after the pass began need no reading: a later pass covers them.
      if (page.length === 100 && BigInt(cursor) < BigInt(snowflakeAt(scan))) {
        this.sql.exec("UPDATE cards SET cursor = ?, scan = ?, due = ? WHERE marker = ?", cursor, scan, now, card.marker);
        return;
      }
      if (!await proven()) return this.#retire(card.marker);
      // A pass counts once the create had settled before it began: even an ambiguous create that
      // already had a copy deleted may still land another until then.
      const begun = card.begun ?? card.started;
      const settled = card.state !== "unresolved" || scan >= begun + SETTLED_MS;
      // A permission revoked for exactly one page and restored before the check can fake one
      // readable pass, so two separate passes must agree.
      if (settled && card.proofs >= 1) return this.#retire(card.marker);
      this.sql.exec("UPDATE cards SET cursor = NULL, scan = NULL, proofs = ?, due = ? WHERE marker = ?",
        settled ? card.proofs + 1 : 0, settled ? now + MINUTE : Math.max(now + MINUTE, begun + SETTLED_MS), card.marker);
    } catch (error) {
      const failures = card.failures + 1;
      const exhausted = now - card.ended >= DAY;
      if (exhausted && !card.alerted) {
        // Alerts ops once; the record keeps retrying daily.
        console.error(JSON.stringify({ event: "music_card_cleanup_exhausted", failures, state: card.state,
          reason: error instanceof CleanupError ? error.message : "unexpected" }));
      }
      // A valid Retry-After, counted from the 429's arrival, only ever extends the backoff; malformed timing keeps it.
      const wait = error instanceof CleanupError ? error.retryAfter : undefined;
      const limit = wait === undefined ? undefined : Date.now() + wait;
      this.sql.exec("UPDATE cards SET failures = ?, alerted = ?, due = ? WHERE marker = ?",
        failures, Number(exhausted || card.alerted === 1), Math.max(now + retryDelay(failures, now - card.ended), limit ?? 0), card.marker);
      // After the retry is recorded: a refused alert never holds up cleanup. An undelivered one is reported again on the next daily retry.
      if (exhausted && !card.alerted && !await notifyOps(this.env, "music_card_cleanup_exhausted")) {
        this.sql.exec("UPDATE cards SET alerted = 0 WHERE marker = ?", card.marker);
      }
      return limit;
    }
  }

  /** A Discord JSON read: GONE when Discord says the target is gone with one of `gones`, else `<label>_<status>` fails. */
  async #read(token: string, path: string, label: string, ...gones: number[]): Promise<unknown> {
    const response = await discord(token, path);
    if (response.status !== 200) {
      if (response.status === 429) await rateLimited(label, response);
      if (await gone(response, ...gones)) return GONE;
      fail(`${label}_${response.status}`);
    }
    try {
      return await response.json(); // unbounded-read-ok: a Discord API JSON response, expires 2027-06-30
    } catch {
      fail(`${label}_json`);
    }
  }

  /** Whether this bot has View Channel and Read Message History in `channel`, computed as Discord does; null if the channel is gone. */
  async #canReadHistory(token: string, self: string, channel: string): Promise<boolean | null> {
    const { guild } = this.sql.exec<{ guild: string }>("SELECT guild FROM meta").one();
    // The channel first: once it (or its guild) is gone, nothing else needs reading.
    const read = await this.#read(token, `/channels/${channel}`, "channel", UNKNOWN_CHANNEL);
    if (read === GONE) return null;
    const target = read as Record<string, unknown>;
    // One at a time, so a 429's Retry-After is never lost behind the other read's failure.
    const server = await this.#read(token, `/guilds/${guild}`, "guild") as Record<string, unknown>;
    const member = await this.#read(token, `/guilds/${guild}/members/${self}`, "member") as Record<string, unknown>;
    try {
      if (target.guild_id !== guild) return false;
      if (server.owner_id === self) return true;
      const held = new Set([guild, ...(member.roles as string[])]);
      let permissions = 0n;
      for (const role of server.roles as { id: string; permissions: string }[]) {
        if (held.has(role.id)) permissions |= BigInt(role.permissions);
      }
      if (permissions & ADMINISTRATOR) return true;
      const overwrites = target.permission_overwrites as { id: string; type: number; allow: string; deny: string }[];
      const apply = (list: typeof overwrites) => {
        let allow = 0n;
        let deny = 0n;
        for (const overwrite of list) {
          allow |= BigInt(overwrite.allow);
          deny |= BigInt(overwrite.deny);
        }
        permissions = (permissions & ~deny) | allow;
      };
      apply(overwrites.filter((overwrite) => overwrite.type === 0 && overwrite.id === guild));
      apply(overwrites.filter((overwrite) => overwrite.type === 0 && overwrite.id !== guild && held.has(overwrite.id)));
      apply(overwrites.filter((overwrite) => overwrite.type === 1 && overwrite.id === self));
      return (permissions & VIEW_CHANNEL) !== 0n && (permissions & READ_MESSAGE_HISTORY) !== 0n;
    } catch {
      fail("permissions_shape");
    }
  }

  #retire(marker: string): undefined {
    this.sql.exec("DELETE FROM cards WHERE marker = ?", marker);
  }

  private readonly botUsers = new Map<number, string>();

  /** The identity's bot user ID, which authors its cards. */
  async #botUser(identity: number, token: string): Promise<string> {
    const known = this.botUsers.get(identity);
    if (known) return known;
    const id = (await this.#read(token, "/users/@me", "bot_user") as { id?: unknown } | null)?.id;
    if (typeof id !== "string" || !SNOWFLAKE.test(id)) fail("bot_user_shape");
    this.botUsers.set(identity, id);
    return id;
  }
}
