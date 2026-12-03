import { DurableObject } from "cloudflare:workers";
import type { MusicBot } from "./bot.ts";
import type { Press } from "./interactions.ts";

export interface MusicEnv {
  GUILD_MUSIC: DurableObjectNamespace<GuildMusic>;
  MUSIC_BOT: DurableObjectNamespace<MusicBot>;
  /** Active identities 1..K (K <= 3); anything else is an empty pool. */
  MUSIC_POOL_SIZE?: string;
  /** The one guild this deployment serves; the pool's credentials never span guilds. */
  MUSIC_GUILD_ID?: string;
  NNTUNE_API_BASE?: string;
  NNTUNE_API_KEY?: string;
  [token: `MUSIC_BOT_TOKEN_${number}`]: string | undefined;
  /** Each identity's application public key (hex), for its Interactions Endpoint. */
  [key: `MUSIC_BOT_PUBKEY_${number}`]: string | undefined;
  [app: `MUSIC_BOT_APP_${number}`]: string | undefined;
}

type Slot = { identity: number; epoch: number; channel: string | null; expires: number | null; stopping: number };

const MINUTE = 60_000;
// A stop claim older than this was abandoned by a reset and is retried. A failed
// stop backdates its claim so the next attempt, from any caller, waits a minute.
const STOP_CLAIM_MS = 2 * MINUTE;
// An unanswered stop is a failed stop.
const STOP_TIMEOUT_MS = 30_000;
export const LEASE_MS = 90_000; // music-core lease.rs; heartbeats renew every 30 s.
export const SNOWFLAKE = /^[1-9]\d{16,19}$/;
// Ephemeral refusals for a card press.
export const ENDED = "This player has ended.";
export const NOT_LISTENING = "Join the player's voice channel to use its controls.";
export const UNAVAILABLE = "The player couldn't take that right now. Try again.";

export function poolSize(env: MusicEnv): number {
  return /^[0-3]$/.test(env.MUSIC_POOL_SIZE ?? "") ? Number(env.MUSIC_POOL_SIZE) : 0;
}

/**
 * One per guild: the single writer for bot-identity leases and epochs.
 * Holds no member data. An identity is reassigned only after its old
 * container's exit is confirmed.
 */
export class GuildMusic extends DurableObject<MusicEnv> {
  protected readonly sql = this.ctx.storage.sql;

  constructor(ctx: DurableObjectState, env: MusicEnv) {
    super(ctx, env);
    for (const ddl of [
      "CREATE TABLE IF NOT EXISTS slots (identity INTEGER PRIMARY KEY, epoch INTEGER NOT NULL, channel TEXT, expires INTEGER, stopping INTEGER NOT NULL)",
      "CREATE TABLE IF NOT EXISTS meta (id INTEGER PRIMARY KEY, guild TEXT NOT NULL)",
      // Interaction IDs already handled, kept while their signature could still be accepted.
      "CREATE TABLE IF NOT EXISTS presses (id TEXT PRIMARY KEY, expires INTEGER NOT NULL)", "CREATE INDEX IF NOT EXISTS presses_expires ON presses (expires)",
    ]) this.sql.exec(ddl);
  }

  protected rows<T>(query: string, ...args: (string | number | null)[]): T[] {
    return this.sql.exec(query, ...args).toArray() as T[];
  }

  /** Pins this object to the deployment's one guild. */
  private bind(guild: string) {
    // This object must be the guild's named one, so one pool has exactly one allocator.
    if (!SNOWFLAKE.test(guild) || guild !== this.env.MUSIC_GUILD_ID
      || !this.ctx.id.equals(this.env.GUILD_MUSIC.idFromName(guild))) throw RangeError("invalid guild");
    const [bound] = this.rows<{ guild: string }>("INSERT INTO meta VALUES (1, ?) ON CONFLICT (id) DO UPDATE SET guild = guild RETURNING guild", guild);
    if (bound!.guild !== guild) throw RangeError("guild mismatch");
  }

  private bot(identity: number) {
    const { guild } = this.sql.exec<{ guild: string }>("SELECT guild FROM meta").one();
    return this.env.MUSIC_BOT.getByName(`${guild}:${identity}`);
  }

  private busy(): { busy: string[] } {
    return { busy: this.rows<{ channel: string }>(
      "SELECT DISTINCT channel FROM slots WHERE channel IS NOT NULL ORDER BY channel",
    ).map((row) => row.channel) };
  }

  /** The identity already in `channel`, else a free one. An expired holder is stopped and confirmed first. */
  async lease(guild: string, channel: string): Promise<{ identity: number; epoch: number } | { busy: string[] }> {
    this.bind(guild);
    if (!SNOWFLAKE.test(channel)) throw RangeError("invalid channel");
    const pool = poolSize(this.env);
    for (let identity = 1; identity <= pool; identity++) this.sql.exec("INSERT OR IGNORE INTO slots VALUES (?, 0, NULL, NULL, 0)", identity);
    const now = Date.now();
    // Every held slot counts, including identities a smaller pool no longer grants.
    const slots = this.rows<Slot>("SELECT * FROM slots ORDER BY identity");
    // A channel keeps its identity until that container's exit is confirmed: an
    // expired or stopping holder is reaped first, never joined by a spare.
    const same = slots.find((slot) => slot.channel === channel);
    if (same && same.expires! > now && same.stopping === 0) {
      return same.identity <= pool ? { identity: same.identity, epoch: same.epoch } : this.busy(); // draining
    }
    const grantable = slots.filter((slot) => slot.identity <= pool && slot !== same);
    const candidates = [...(same ? [same] : []),
      ...grantable.filter((slot) => slot.expires === null && slot.stopping === 0),
      ...grantable.filter((slot) => slot.expires !== null && slot.expires <= now && slot.stopping <= now - STOP_CLAIM_MS),
    ];
    for (const slot of candidates) {
      if (slot.expires !== null && !await this.reap(slot)) {
        if (slot === same) break;
        continue;
      }
      // Another request may have reserved this channel while a stop was confirmed.
      const held = this.held(channel, pool);
      if (held) return held;
      if (slot.identity > pool) continue; // a retired identity is reaped, never reassigned
      // Conditional on the slot still being vacant after any await above.
      const [taken] = this.rows<Slot>(
        "UPDATE slots SET epoch = epoch + 1, channel = ?, expires = ? WHERE identity = ? AND epoch = ? AND expires IS NULL AND stopping = 0 RETURNING *",
        channel, Date.now() + LEASE_MS, slot.identity, slot.epoch,
      );
      if (taken) {
        await this.arm();
        return { identity: taken.identity, epoch: taken.epoch };
      }
    }
    await this.arm(); // a failed stop above needs its retry armed
    return this.held(channel, pool) ?? this.busy();
  }

  /** Any reservation of `channel`: its live grant, or busy while it awaits exit or drains. */
  private held(channel: string, pool: number) {
    const [slot] = this.rows<Slot>("SELECT * FROM slots WHERE channel = ?", channel);
    if (!slot) return;
    return slot.expires! > Date.now() && slot.stopping === 0 && slot.identity <= pool
      ? { identity: slot.identity, epoch: slot.epoch } : this.busy();
  }

  /** Heartbeat renewal. False means the caller is stale and must exit. */
  async renew(identity: number, epoch: number): Promise<boolean> {
    const now = Date.now();
    // Identities removed from the pool are refused so their containers drain.
    const renewed = this.rows("UPDATE slots SET expires = ? WHERE identity = ? AND epoch = ? AND stopping = 0 AND expires > ? AND identity <= ? RETURNING identity",
      now + LEASE_MS, identity, epoch, now, poolSize(this.env)).length === 1;
    if (renewed) await this.arm();
    return renewed;
  }

  /** Trusted MusicBot callback: the identity's container exit is already confirmed. */
  async release(identity: number, epoch: number): Promise<void> {
    this.ended(identity, epoch);
    await this.arm();
  }

  /** Vacates the slot. Subclass hooks run in the same synchronous step. */
  protected ended(identity: number, epoch: number) {
    this.sql.exec("UPDATE slots SET channel = NULL, expires = NULL, stopping = 0 WHERE identity = ? AND epoch = ?", identity, epoch);
  }

  /**
   * A verified card press: the identity's live session must own the card's channel and the
   * clicker must be in that voice channel now. The container checks the card's marker,
   * revision and the DJ and vote rules. Returns the refusal to show, or null.
   */
  async press(press: Press): Promise<string | null> {
    this.bind(press.guild);
    const now = Date.now();
    this.sql.exec("DELETE FROM presses WHERE expires <= ?", now);
    // A replayed or expired signed press does nothing; each claim lasts until its signature expires.
    if (now >= press.until || !this.rows("INSERT INTO presses VALUES (?, ?) ON CONFLICT DO NOTHING RETURNING id", press.id, press.until).length) return null;
    const live = (epoch?: number) => this.rows<Slot>(
      "SELECT * FROM slots WHERE identity = ? AND channel = ? AND expires > ? AND stopping = 0 AND identity <= ? AND epoch = coalesce(?, epoch)",
      press.identity, press.channel, Date.now(), poolSize(this.env), epoch ?? null)[0];
    const slot = live();
    const token = this.env[`MUSIC_BOT_TOKEN_${press.identity}`];
    if (!slot) return ENDED;
    if (!token) return UNAVAILABLE;
    // Fresh from Discord with this identity's own token, never a cache (plan §4.1).
    const response = await fetch(`https://discord.com/api/v10/guilds/${press.guild}/voice-states/${press.user}`, {
      headers: { authorization: `Bot ${token}` }, redirect: "manual", signal: AbortSignal.timeout(10_000),
    });
    if (response.status === 404) return (await response.body?.cancel(), NOT_LISTENING);
    if (response.status !== 200) return (await response.body?.cancel(), UNAVAILABLE);
    const state = await response.json<{ channel_id?: unknown }>().catch(() => null);
    if (state?.channel_id !== slot.channel) return NOT_LISTENING;
    // The lease may have expired or begun stopping during the lookup.
    const current = live(slot.epoch);
    return current ? this.bot(press.identity).press(slot.epoch, press, current.expires!) : ENDED;
  }

  /** Stop-and-confirm before the slot can be reassigned. `stopping` holds the claim time. */
  private async reap(slot: Slot): Promise<boolean> {
    const now = Date.now();
    if (this.rows("UPDATE slots SET stopping = ? WHERE identity = ? AND epoch = ? AND expires <= ? AND stopping <= ? RETURNING identity",
      now, slot.identity, slot.epoch, now, now - STOP_CLAIM_MS).length !== 1) return false;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      stopped = await Promise.race([this.bot(slot.identity).stopAndConfirm(slot.epoch),
        new Promise<boolean>((resolve) => { timer = setTimeout(() => resolve(false), STOP_TIMEOUT_MS); })]);
    } catch { /* retried after a minute */ } finally { clearTimeout(timer); }
    if (stopped) this.ended(slot.identity, slot.epoch);
    else this.sql.exec("UPDATE slots SET stopping = ? WHERE identity = ? AND epoch = ? AND stopping = ?",
      Date.now() - STOP_CLAIM_MS + MINUTE, slot.identity, slot.epoch, now);
    return stopped;
  }

  /** Earliest pending work; subclasses add their own due times. */
  protected nextDue(now: number): number {
    const { due } = this.sql.exec<{ due: number | null }>(
      "SELECT min(CASE WHEN stopping > 0 THEN stopping + ? ELSE expires END) AS due FROM slots WHERE expires IS NOT NULL", STOP_CLAIM_MS).one();
    return due ?? Infinity;
  }

  /** Only ever moves the alarm earlier, so renewals cannot postpone a pending retry. */
  protected async arm() {
    const now = Date.now();
    const next = Math.max(this.nextDue(now), now);
    const pending = await this.ctx.storage.getAlarm();
    if (next !== Infinity && (pending === null || next < pending)) await this.ctx.storage.setAlarm(next);
  }

  override async alarm() {
    const now = Date.now();
    // Each reap claims its slot synchronously; arm the fallback retry before awaiting any stop.
    const stops = this.rows<Slot>("SELECT * FROM slots WHERE expires <= ? AND stopping <= ?", now, now - STOP_CLAIM_MS)
      .map((slot) => this.reap(slot));
    await this.arm();
    await Promise.all(stops);
    await this.arm();
  }
}
