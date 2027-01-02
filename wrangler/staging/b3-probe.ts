// Staging-only entry for the B3 room-permission probe (music-staging-b3-probe.yml).
// It serves the pinned music source unchanged but for these isolating differences:
// - each Durable Object sees a per-run control key, no two-bot binding and an NNTune origin answered here;
// - the player's container is synthetic: a session runs and answers commands, but no process or audio starts;
// - every Discord read the music code makes is recorded with the identity that made it and what Discord answered;
// - a play the runner asks to hold waits at its track lookup, which every revision makes before its last Discord reads,
//   until the runner has made and confirmed a change in Discord and releases it;
// - each session records the runs whose plays leased it, so a run controls and ends only sessions it alone started, and a
//   later command can end a killed run's sessions (`end`) without a member in the room.
// Recorded reads hold IDs only inside this Worker; the /b3-probe handler turns them into evidence about the call's
// own member, room and guild, and computes the permissions those reads imply, before anything leaves.
// The only route is POST /b3-probe. Nothing reaches two-bot or NNTune.
import { GuildMusic as Guild, MusicBot as Bot } from "../src/music/index.ts";
import { PLAY_ROUTE, SESSION_ROUTE } from "../src/music/control.ts";
import { poolSize, type Lease, type MusicEnv, type Start } from "../src/music/guild.ts";

export { Catalogue, ContainerProxy, MusicControl } from "../src/music/index.ts";

type ProbeEnv = MusicEnv & { MUSIC_SMOKE_AUTH?: string; MUSIC_SMOKE_EXPIRES_AT?: string; MUSIC_GUILD_ID?: string };
type Kind = "voice" | "channel" | "guild" | "member" | "other";
/** One Discord read as made inside this Worker: who made it, with which identity, the object it named and what came back. */
type Read = { by: "guild" | "player"; read: Kind; as: "player" | "other"; status: number; id: string; body: Record<string, unknown> | null };
/** What one synthetic player took since the last take: the commands it received and how many tracks it holds queued. */
type Player = { identity: number; received: string[]; queued: number };
export type Trace = { reads: Read[]; received: string[]; players: Player[]; hold: Hold["state"] | "unused" | null };
const MUSIC_BITS = { view_channel: 1n << 10n, connect: 1n << 20n, use_application_commands: 1n << 31n };

const KEY = /^[a-f0-9]{64}$/;
const SNOWFLAKE = /^[1-9][0-9]{16,19}$/;
const ID = /^[1-9][0-9]{0,19}$/;
/** A Discord ID: digits without a leading zero, below 2^64. A snowflake is also 17 to 20 digits long. */
const id = (value: unknown): value is string => typeof value === "string" && ID.test(value) && BigInt(value) < 1n << 64n;
const snowflake = (value: unknown): value is string => id(value) && SNOWFLAKE.test(value);
const BITS = /^[0-9]+$/;
const NONCE = /^[a-f0-9]{32}$/;
/** The runner names its run in this header on every request. A call without it is some other caller's. */
const RUN_HEADER = "x-b3-run";
// The music source accepts only nntune.com origins; this one is answered in-process and never resolved.
const OFFLINE = "https://b3-offline.nntune.com";
/**
 * A synthetic recording the offline NNTune answers with a one-minute track, so an allowed start reaches the player. Not
 * exported: this file is the Worker's entry, and workerd refuses to start one that exports anything but handlers.
 */
const PROBE_RECORDING = "00000000-0000-4000-8000-0000000000b3";
const utf8 = new TextEncoder();

// The fetch this module installed, so a second probeEnv in the same isolate leaves it in place.
let installed: typeof fetch | undefined;
// Reads in this isolate since the last take. Probe calls run one at a time, so each object takes only its own.
const reads: Read[] = [];
let reader: Read["by"] = "guild";
// The pool's player identities' Authorization headers, so a read can be attributed without a token leaving this isolate.
let playerAuthorizations = new Set<string>();

/**
 * A play held at its track lookup. The runner asks whether it is held, changes Discord, confirms the change and releases
 * it. The lookup's own deadline (3 s in listenMetadata) runs during the hold, so a hold ends by HOLD_MS, or sooner if the
 * lookup is aborted, and is then expired: the lookup goes on as it would have, and no answer it gives counts as evidence.
 * Holds live in the GuildMusic object's isolate, where both the lookup and the runner's hold requests run.
 */
type Hold = { state: "armed" | "held" | "released" | "expired"; claimed: boolean; ends: number; reached: () => void; whenReached: Promise<void>;
  release: () => void; whenReleased: Promise<void> };
const HOLD_ROUTE = "/b3-hold";
const ROOMS_ROUTE = "/b3-rooms";
const END_ROUTE = "/b3-end";
const HOLD_MS = 2_000;
// How long `held` waits for the play to reach its lookup.
const REACH_MS = 5_000;
const holds = new Map<string, Hold>();
// The hold of the play in progress.
let holding: Hold | undefined;

function holdFor(nonce: string): Hold {
  let hold = holds.get(nonce);
  if (!hold) {
    let reached = () => {}, release = () => {};
    const whenReached = new Promise<void>((resolve) => { reached = resolve; });
    const whenReleased = new Promise<void>((resolve) => { release = resolve; });
    hold = { state: "armed", claimed: false, ends: 0, reached, whenReached, release, whenReleased };
    holds.set(nonce, hold);
  }
  return hold;
}

/** Resolves to `value` after `ms`, or to the first of `promise`; the timer never outlives the race. */
async function within<T, U>(promise: Promise<T>, ms: number, value: U): Promise<T | U> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([promise, new Promise<U>((resolve) => { timer = setTimeout(() => resolve(value), ms); })]);
  } finally {
    clearTimeout(timer);
  }
}

/**
 * The runner's hold requests: `held` waits up to REACH_MS for the play to reach its lookup and answers how long the hold
 * has left, `release` lets it go on.
 */
async function holdRequest(request: Request): Promise<Response> {
  const { op, nonce } = await request.json() as { op: "held" | "release"; nonce: string };
  const hold = holdFor(nonce);
  if (op === "release") hold.release();
  const held = op === "held" ? await within(hold.whenReached.then(() => hold.state === "held"), REACH_MS, false) : undefined;
  if (!hold.claimed) holds.delete(nonce);
  return Response.json(op === "held" ? { held, remaining_ms: held ? Math.max(0, hold.ends - Date.now()) : 0 } : { released: true });
}

function readKind(path: string): Kind {
  if (/^\/api\/v10\/guilds\/\d+\/voice-states\/\d+$/.test(path)) return "voice";
  if (/^\/api\/v10\/channels\/\d+$/.test(path)) return "channel";
  if (/^\/api\/v10\/guilds\/\d+$/.test(path)) return "guild";
  if (/^\/api\/v10\/guilds\/\d+\/members\/\d+$/.test(path)) return "member";
  return "other";
}

/** The fields evidence needs from each answer; anything that does not parse is null. */
async function fields(read: Kind, response: Response): Promise<Record<string, unknown> | null> {
  try {
    const body = await response.clone().json() as Record<string, unknown>;
    if (read === "voice") return { user_id: body.user_id, guild_id: body.guild_id, channel_id: body.channel_id, code: body.code };
    if (read === "channel") return { id: body.id, guild_id: body.guild_id, type: body.type, permission_overwrites: body.permission_overwrites };
    if (read === "guild") return { id: body.id, owner_id: body.owner_id, roles: body.roles };
    if (read === "member") return { user_id: (body.user as Record<string, unknown> | undefined)?.id, roles: body.roles };
    return null;
  } catch {
    return null;
  }
}

/** Answers the offline NNTune origin in-process and records each Discord read. Installed once per isolate. */
function patchFetch() {
  if (installed && globalThis.fetch === installed) return;
  const upstream = globalThis.fetch;
  const patched: typeof fetch = async (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin === OFFLINE) {
      const hold = holding;
      if (hold?.state === "armed") {
        hold.state = "held";
        hold.ends = Date.now() + HOLD_MS;
        hold.reached();
        const signal = init?.signal;
        const aborted = new Promise<"expired">((resolve) => {
          if (signal?.aborted) resolve("expired");
          signal?.addEventListener("abort", () => resolve("expired"), { once: true });
        });
        hold.state = await within(Promise.race([hold.whenReleased.then(() => "released" as const), aborted]), HOLD_MS, "expired" as const);
      }
      return url.pathname === `/v1/tracks/${PROBE_RECORDING}`
        ? Response.json({ mbid: PROBE_RECORDING, title: "B3 probe tone", artist: "TWO Staging", duration_ms: 60_000 })
        : new Response(null, { status: 404 });
    }
    if (url.origin !== "https://discord.com" || (init?.method ?? "GET") !== "GET") return upstream(input, init);
    // Recorded in the order asked, not answered: a start reads the member's room and permissions together, and the runner
    // takes the permissions asked for after the last room read. Until Discord answers, status 0 proves nothing.
    const authorization = new Headers(input instanceof Request ? input.headers : init?.headers).get("authorization");
    const entry: Read = { by: reader, read: readKind(url.pathname), status: 0, as: authorization !== null && playerAuthorizations.has(authorization) ? "player" : "other",
      id: url.pathname.split("/").at(-1) ?? "", body: null };
    reads.push(entry);
    try {
      const response = await upstream(input, init);
      entry.body = await fields(entry.read, response);
      entry.status = response.status;
      return response;
    } catch (failure) {
      if (reads.includes(entry)) reads.splice(reads.indexOf(entry), 1);
      throw failure;
    }
  };
  installed = patched;
  globalThis.fetch = patched;
}

export function probeEnv<T extends ProbeEnv>(env: T): T {
  patchFetch();
  const tokens = Array.from({ length: poolSize(env) }, (_, at) => env[`MUSIC_BOT_TOKEN_${at + 1}` as "MUSIC_BOT_TOKEN_1"]);
  playerAuthorizations = new Set(tokens.filter((token) => token).map((token) => `Bot ${token}`));
  return { ...env, MUSIC_CONTROL_HMAC: env.MUSIC_SMOKE_AUTH, TWO_BOT: undefined, LISTENBRAINZ_TOKEN: undefined,
    NNTUNE_API_BASE: OFFLINE, NNTUNE_STREAM_ORIGIN: OFFLINE, NNTUNE_API_KEY: "ntk_b3probe",
    NNTUNE_ACCESS_CLIENT_ID: undefined, NNTUNE_ACCESS_CLIENT_SECRET: undefined,
    MUSIC_BOT_APP_1: undefined, MUSIC_BOT_APP_2: undefined, MUSIC_BOT_APP_3: undefined, MUSIC_HISTORY: undefined };
}

export class GuildMusic extends Guild {
  // The run whose call is in progress, or "" for any other caller and the alarm. They take turns (see `#turn`).
  #run = "";
  #last: Promise<unknown> = Promise.resolve();

  constructor(ctx: DurableObjectState, env: ProbeEnv) {
    super(ctx, probeEnv(env));
    ctx.storage.sql.exec("CREATE TABLE IF NOT EXISTS b3_sessions (identity INTEGER, epoch INTEGER, run TEXT, PRIMARY KEY (identity, epoch, run))");
    ctx.storage.sql.exec("CREATE TABLE IF NOT EXISTS b3_ended (run TEXT PRIMARY KEY)");
  }

  /**
   * Calls and the alarm, all that can lease a session here, run one at a time, so a session leased during a turn is its
   * caller's and `end` finds every call before it finished. Each has its own deadlines, so a turn waits for the last without one.
   */
  #turn<T>(run: string, work: () => Promise<T>): Promise<T> {
    const turn = this.#last.then(() => {
      this.#run = run;
      return work();
    });
    this.#last = turn.catch(() => {});
    return turn;
  }

  override alarm(): Promise<void> {
    return this.#turn("", () => super.alarm());
  }

  /** Every play leases its room's session before it reaches a player, so this records whose plays a session holds. */
  override lease(guild: string, channel: string, start: Start): Promise<Lease | { refused: 403 | 408 | 503 }>;
  override lease(guild: string, channel: string): Promise<Lease>;
  override async lease(guild: string, channel: string, start?: Start) {
    const grant = start ? await super.lease(guild, channel, start) : await super.lease(guild, channel);
    if ("identity" in grant) this.ctx.storage.sql.exec("INSERT OR IGNORE INTO b3_sessions VALUES (?, ?, ?)", grant.identity, grant.epoch, this.#run);
    return grant;
  }

  /** Every session bound to a room: `own` if `run` leased it, `shared` if any other caller did. An epoch is never reused. */
  #bound(run: string) {
    const leased = "EXISTS (SELECT 1 FROM b3_sessions AS b WHERE b.identity = slots.identity AND b.epoch = slots.epoch AND b.run";
    return this.ctx.storage.sql.exec<{ identity: number; epoch: number; channel: string; own: number; shared: number }>(
      `SELECT identity, epoch, channel, ${leased} = ?) AS own, ${leased} != ?) AS shared FROM slots WHERE channel IS NOT NULL`, run, run).toArray();
  }

  /**
   * Ends every session `run` alone started, through the player's own stop for that epoch, so a later session of the same
   * player is never touched. The run is refused from now on, and calls it already made finish first: nothing of it can
   * start after this answer. A session another caller also played into is left playing. Safe to repeat.
   */
  async #end(request: Request): Promise<Response> {
    const { run } = await request.json() as { run: string };
    const { sql } = this.ctx.storage;
    sql.exec("INSERT OR IGNORE INTO b3_ended VALUES (?)", run);
    return this.#turn("", async () => {
      const guild = (this.env as ProbeEnv).MUSIC_GUILD_ID ?? "";
      for (const { identity, epoch, own, shared } of this.#bound(run)) {
        if (own && !shared && await this.env.MUSIC_BOT.getByName(`${guild}:${identity}`).stopAndConfirm(epoch)) await this.release(identity, epoch);
      }
      const left = this.#bound(run).filter(({ own }) => own);
      sql.exec("DELETE FROM b3_sessions WHERE NOT EXISTS (SELECT 1 FROM slots WHERE slots.identity = b3_sessions.identity AND slots.epoch = b3_sessions.epoch AND channel IS NOT NULL)");
      return Response.json({ shared: left.filter(({ shared }) => shared).length, running: left.filter(({ shared }) => !shared).length });
    });
  }

  /** Whether a call `run` names may go on: the run is not ended, and its room has no session but one it alone started. */
  async #admits(run: string, request: Request): Promise<boolean> {
    if (!run) return true;
    const { channel_id } = await request.clone().json() as { channel_id: string };
    return this.ctx.storage.sql.exec("SELECT run FROM b3_ended WHERE run = ?", run).toArray().length === 0
      && this.#bound(run).every(({ channel, own, shared }) => channel !== channel_id || own && !shared);
  }

  override async fetch(request: Request): Promise<Response> {
    const route = new URL(request.url).pathname;
    if (route === HOLD_ROUTE) return holdRequest(request);
    if (route === ROOMS_ROUTE) return this.#rooms(request);
    if (route === END_ROUTE) return this.#end(request);
    const run = request.headers.get(RUN_HEADER) ?? "";
    return this.#turn(run, async () => await this.#admits(run, request) ? this.#call(request) : new Response(null, { status: 409 }));
  }

  /** The pinned handler's answer, with the reads it and the players made, what each player received and the call's hold. */
  async #call(request: Request): Promise<Response> {
    const nonce = request.headers.get("x-b3-hold");
    reads.length = 0;
    reader = "guild";
    const hold = nonce ? holdFor(nonce) : undefined;
    if (hold) hold.claimed = true;
    holding = hold;
    let answer: Response;
    try {
      answer = await super.fetch(request);
    } finally {
      holding = undefined;
      if (nonce) holds.delete(nonce);
    }
    const own = reads.splice(0);
    const guild = (this.env as ProbeEnv).MUSIC_GUILD_ID ?? "";
    const players: (Player & { reads: Read[] })[] = [];
    for (let identity = 1; identity <= Math.max(poolSize(this.env), 1); identity++) {
      const taken = await (this.env.MUSIC_BOT.getByName(`${guild}:${identity}`) as unknown as { take(): Promise<Omit<Player, "identity"> & { reads: Read[] }> }).take();
      players.push({ identity, ...taken });
    }
    const trace: Trace = { reads: [...own, ...players.flatMap((player) => player.reads)], received: players.flatMap((player) => player.received),
      players: players.map(({ identity, received, queued }) => ({ identity, received, queued })),
      hold: hold ? hold.state === "armed" ? "unused" : hold.state : null };
    const headers = new Headers(answer.headers);
    headers.set("x-b3-trace", JSON.stringify(trace));
    return new Response(answer.body, { status: answer.status, headers });
  }

  /**
   * Which player holds each named room and each player's queue, read without controlling anything. A slot bound to a room
   * holds it in any state (starting, stopping or past its lease) until its release clears the binding.
   */
  async #rooms(request: Request): Promise<Response> {
    const { channels } = await request.json() as { channels: string[] };
    const bound = this.ctx.storage.sql.exec<{ identity: number; channel: string }>("SELECT identity, channel FROM slots WHERE channel IS NOT NULL").toArray();
    const guild = (this.env as ProbeEnv).MUSIC_GUILD_ID ?? "";
    const players = [];
    for (let identity = 1; identity <= Math.max(poolSize(this.env), 1); identity++) {
      players.push({ identity, queued: await (this.env.MUSIC_BOT.getByName(`${guild}:${identity}`) as unknown as { queued(): Promise<number> }).queued() });
    }
    return Response.json({ rooms: channels.map((channel) => bound.find((slot) => slot.channel === channel)?.identity ?? null), players });
  }
}

export class MusicBot extends Bot {
  /** The synthetic player's queue length, read without taking its trace. */
  async queued(): Promise<number> {
    return this.#queued;
  }

  #received: string[] = [];
  #reads: Read[] = [];
  #queued = 0;
  // The release a synthetic stop starts, as the real container's exit would. A take waits for it, so the answer to a stop
  // leaves the guild slot released and the next call sees the session over.
  stopping: Promise<unknown> = Promise.resolve();

  constructor(ctx: DurableObjectState<{}>, env: ProbeEnv) {
    const holder: { bot?: MusicBot } = {};
    const runtime = synthetic(() => holder.bot!);
    // Set on the runtime's own state object: workerd refuses to construct a Durable Object from a wrapper around it.
    Object.defineProperty(ctx, "container", { value: runtime });
    super(ctx, probeEnv(env));
    holder.bot = this;
    // The SDK's start would wait on a real process; the synthetic one is up at once.
    this.startAndWaitForPorts = (async () => { runtime.running = true; }) as Bot["startAndWaitForPorts"];
  }

  /** Commands the synthetic player received and the reads this object made since the last take, and its queue's length. */
  async take(): Promise<{ reads: Read[]; received: string[]; queued: number }> {
    await this.stopping;
    const trace = { reads: [...this.#reads, ...reads.splice(0).map((read) => ({ ...read, by: "player" as const }))], received: this.#received,
      queued: this.#queued };
    this.#reads = [];
    this.#received = [];
    return trace;
  }

  /** A command the synthetic player took: an enqueue adds a track to its queue, a stop ends the session and empties it. */
  received(action: string) {
    this.#received.push(action);
    if (action === "enqueue") this.#queued++;
    if (action === "stop") this.exited();
  }

  /** The queue lives in the player's process: any exit empties it, a stop's or one the lease's end or `end` forces. */
  exited() {
    this.#queued = 0;
  }

  override async enqueue(...args: Parameters<Bot["enqueue"]>) {
    return this.#reading(() => super.enqueue(...args));
  }

  override async command(...args: Parameters<Bot["command"]>) {
    return this.#reading(() => super.command(...args));
  }

  async #reading<T>(run: () => Promise<T>): Promise<T> {
    const mark = reads.length;
    reader = "player";
    try {
      return await run();
    } finally {
      reader = "guild";
      this.#reads.push(...reads.splice(mark));
    }
  }
}

/** A container that is running once started and answers player commands with 204; stop exits it as the real player does. */
function synthetic(bot: () => MusicBot) {
  const runtime = {
    running: false,
    start: () => { throw Error("the B3 probe never starts a player process"); },
    monitor: () => new Promise<never>(() => {}),
    signal: () => { runtime.running = false; bot().exited(); },
    destroy: async () => { runtime.running = false; bot().exited(); },
    setInactivityTimeout: async () => {},
    getTcpPort: () => ({
      fetch: async (_url: string, init: RequestInit = {}) => {
        const { action } = JSON.parse(String(init.body ?? "{}")) as { action?: string };
        bot().received(action ?? "unknown");
        if (action === "stop") {
          bot().stopping = new Promise<void>((resolve) => queueMicrotask(resolve)).then(() => {
            runtime.running = false;
            return bot().onStop({ exitCode: 0 });
          }).catch(() => {});
        }
        return new Response(null, { status: 204 });
      },
    }),
  };
  return runtime;
}

async function signed(key: string, path: string, body: Uint8Array): Promise<Headers> {
  const nonce = crypto.getRandomValues(new Uint8Array(16));
  const time = Math.floor(Date.now() / 1000);
  const fields = [utf8.encode("POST"), utf8.encode(path)];
  const prefix = utf8.encode("two-music-control-v1\x01");
  const data = new Uint8Array(prefix.length + 72 + fields[0]!.length + fields[1]!.length);
  data.set(prefix);
  const view = new DataView(data.buffer);
  let offset = prefix.length;
  for (const field of fields) {
    view.setBigUint64(offset, BigInt(field.length));
    data.set(field, offset + 8);
    offset += 8 + field.length;
  }
  data.set(new Uint8Array(await crypto.subtle.digest("SHA-256", body)), offset);
  view.setBigUint64(offset + 32, BigInt(time));
  data.set(nonce, offset + 40);
  const hmac = await crypto.subtle.importKey("raw", Uint8Array.from(key.match(/../g)!, (byte) => parseInt(byte, 16)),
    { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const hex = (bytes: Uint8Array) => Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return new Headers({ "content-type": "application/json", "x-music-timestamp": String(time), "x-music-nonce": hex(nonce),
    "x-music-signature": hex(new Uint8Array(await crypto.subtle.sign("HMAC", hmac, data))) });
}

const ACTIONS = ["play", "resume", "previous", "pause", "skip", "stop"];

/**
 * One direct test call: a play or a control from `member_id` in `channel_id`, signed as two-bot would sign it. A play with
 * `hold` waits at its track lookup until the runner releases it (`release`) after asking whether it is held there (`held`):
 * those two name only the play's nonce. `rooms` names up to three rooms and reads who holds them, controlling nothing.
 * `end` names a run and ends the sessions it alone started.
 */
async function probe(request: Request, env: ProbeEnv): Promise<Response> {
  const key = env.MUSIC_SMOKE_AUTH ?? "", guild = env.MUSIC_GUILD_ID ?? "";
  const expires = Number(env.MUSIC_SMOKE_EXPIRES_AT ?? "");
  if (!KEY.test(key) || !snowflake(guild) || !(Date.now() < expires)) return new Response(null, { status: 404 });
  const supplied = /^Bearer ([a-f0-9]{64})$/.exec(request.headers.get("authorization") ?? "")?.[1];
  if (!supplied || !crypto.subtle.timingSafeEqual(utf8.encode(supplied), utf8.encode(key))) return new Response(null, { status: 401 });
  const run = request.headers.get(RUN_HEADER);
  if (run !== null && !NONCE.test(run)) return new Response(null, { status: 400 });
  let input: { channel_id?: unknown; member_id?: unknown; action?: unknown; nonce?: unknown; hold?: unknown } | null;
  try { input = await request.json(); } catch { return new Response(null, { status: 400 }); }
  if (typeof input !== "object" || input === null) return new Response(null, { status: 400 });
  const { channel_id, member_id, action, nonce, hold } = input;
  const { channels } = input as { channels?: unknown };
  if (action === "rooms" && typeof nonce === "string" && NONCE.test(nonce) && Object.keys(input).length === 3 && Array.isArray(channels)
    && channels.length > 0 && channels.length <= 3 && channels.every(snowflake) && new Set(channels).size === channels.length) {
    const answer = await env.GUILD_MUSIC.getByName(guild).fetch(new Request(`https://two-music.internal${ROOMS_ROUTE}`,
      { method: "POST", body: JSON.stringify({ channels }) }));
    return Response.json({ request: { action, channels, nonce }, ...await answer.json() as object });
  }
  const { run: ending } = input as { run?: unknown };
  if (action === "end" && typeof nonce === "string" && NONCE.test(nonce) && Object.keys(input).length === 3 && typeof ending === "string" && NONCE.test(ending)) {
    const answer = await env.GUILD_MUSIC.getByName(guild).fetch(new Request(`https://two-music.internal${END_ROUTE}`,
      { method: "POST", body: JSON.stringify({ run: ending }) }));
    return Response.json({ request: { action, run: ending, nonce }, ...await answer.json() as object });
  }
  if ((action === "held" || action === "release") && typeof nonce === "string" && NONCE.test(nonce) && Object.keys(input).length === 2) {
    const answer = await env.GUILD_MUSIC.getByName(guild).fetch(new Request(`https://two-music.internal${HOLD_ROUTE}`,
      { method: "POST", body: JSON.stringify({ op: action, nonce }) }));
    return Response.json({ request: { action, nonce }, ...await answer.json() as object });
  }
  if (!snowflake(channel_id) || !snowflake(member_id)
    || typeof action !== "string" || !ACTIONS.includes(action) || typeof nonce !== "string" || !NONCE.test(nonce)
    || !(hold === undefined || hold === true && action === "play")) {
    return new Response(null, { status: 400 });
  }
  const play = action === "play";
  const path = play ? PLAY_ROUTE : SESSION_ROUTE;
  // A held play keeps the time a waiting request has: the hold spends part of it, the checks after it the rest.
  const body = utf8.encode(JSON.stringify({ guild_id: guild, channel_id, member_id, expires_at_ms: Date.now() + (hold ? 30_000 : 8_000),
    ...(play ? { recording_mbid: PROBE_RECORDING } : { action }) }));
  const headers = await signed(key, path, body);
  if (hold) headers.set("x-b3-hold", nonce);
  if (run) headers.set(RUN_HEADER, run);
  const answer = await env.GUILD_MUSIC.getByName(guild).fetch(new Request(`https://two-music.internal${path}`, { method: "POST", body, headers }));
  const trace = JSON.parse(answer.headers.get("x-b3-trace") ?? '{"reads":[],"received":[],"players":[],"hold":null}') as Trace;
  const kind = answer.headers.get("content-type")?.includes("json") ? ((await answer.json()) as { kind?: string }).kind ?? null : null;
  // The request echoed back, so the runner can tell this answer is for the call it made and no other.
  return Response.json({ request: { action, channel_id, member_id, guild_id: guild, nonce, ...(hold ? { hold } : {}) }, status: answer.status, kind,
    received: trace.received, players: trace.players, hold: trace.hold, ...evidence(trace.reads, guild, channel_id, member_id) });
}

/**
 * IDs stop here. Each read becomes what it was about relative to this call (its member, room and guild) and, for a voice
 * read, where Discord placed the member: in the room or elsewhere (a 200 naming them and a room ID), in no voice channel
 * (Unknown Voice State, 10065) or unknown (anything else). The permissions are recomputed from the last voice read's own
 * channel, guild and member answers, independently of the code under test, and only when all three reads succeeded, named
 * this call's objects and hold whole permission data (see `permissionData`).
 */
function evidence(raw: Read[], guild: string, room: string, member: string) {
  // Whom a successful answer is about by its own body, not by the path asked: a 200 naming someone else is about "other".
  const named = ({ read, status, id, body }: Read) => status !== 200 ? id : read === "voice" || read === "member" ? body?.user_id : body?.id;
  const reads = raw.map((entry) => {
    const { by, read, as, status, id, body } = entry;
    const target = named(entry) === id ? id : undefined;
    const about = read === "voice" || read === "member" ? (target === member ? "caller" : "other")
      : read === "channel" ? (target === room ? "room" : "other") : read === "guild" ? (target === guild ? "fixture" : "other") : "other";
    if (read !== "voice") return { by, read, as, status, about };
    // A 200 places the member only when it names them, this guild and a room ID; anything less or contradictory is unknown.
    const channel = status === 200 && body?.user_id === member && body.guild_id === guild && snowflake(body.channel_id)
      ? body.channel_id : undefined;
    const saw = channel === room ? "target" : channel ? "elsewhere" : status === 404 && body?.code === 10065 ? "none" : "unknown";
    return { by, read, as, status, about, saw };
  });
  // Permissions come only from successful player reads after the last voice read that are about this call's objects.
  const voice = raw.map(({ read }) => read).lastIndexOf("voice");
  const answer = (kind: Kind, about: string) => raw[reads.findIndex((read, at) => at > voice && read.read === kind
    && read.status === 200 && read.as === "player" && read.about === about)]?.body;
  const [channel, server, held] = [answer("channel", "room"), answer("guild", "fixture"), answer("member", "caller")];
  const data = channel && server && held ? permissionData(channel, server, held, guild, room, member) : null;
  if (!data) return { reads, permissions: null };
  const bits = effective(guild, member, data);
  const own = data.overwrites.find((overwrite) => overwrite.type === 1 && overwrite.id === member);
  return { reads, permissions: { missing: Object.entries(MUSIC_BITS).filter(([, bit]) => !(bits & bit)).map(([name]) => name),
    overwrite: own ? { allow: own.allow, deny: own.deny } : null } };
}

type Overwrite = { id: string; type: number; allow: string; deny: string };
type PermissionData = { owner: string; roles: Map<string, bigint>; overwrites: Overwrite[]; held: string[] };

/**
 * The room, guild and member answers as whole, consistent permission data, or null. The room must be this guild's voice
 * room with well-formed overwrites, one per target; the guild must list @everyone and every role exactly once with a
 * permission string; the member must hold distinct role IDs the guild lists. Anything less proves nothing.
 */
function permissionData(channel: Record<string, unknown>, server: Record<string, unknown>, held: Record<string, unknown>,
  guild: string, room: string, member: string): PermissionData | null {
  const bits = (value: unknown): value is string => typeof value === "string" && BITS.test(value);
  const { permission_overwrites: overwrites } = channel;
  if (channel.id !== room || channel.guild_id !== guild || ![2, 13].includes(channel.type as number) || !Array.isArray(overwrites)
    || !overwrites.every((o) => id(o?.id) && (o.type === 0 || o.type === 1) && bits(o.allow) && bits(o.deny))
    || new Set(overwrites.map((o) => `${o.type}:${o.id}`)).size !== overwrites.length) return null;
  if (server.id !== guild || !id(server.owner_id) || !Array.isArray(server.roles)
    || !server.roles.every((role) => id(role?.id) && bits(role.permissions))) return null;
  const roles = new Map(server.roles.map((role: { id: string; permissions: string }) => [role.id, BigInt(role.permissions)]));
  if (roles.size !== server.roles.length || !roles.has(guild)) return null;
  if (held.user_id !== member || !Array.isArray(held.roles) || !held.roles.every((role) => id(role) && role !== guild && roles.has(role))
    || new Set(held.roles).size !== held.roles.length) return null;
  return { owner: server.owner_id, roles, overwrites: overwrites as Overwrite[], held: held.roles as string[] };
}

/** Discord's permission rule for a member in a channel: owner, roles, Administrator, then @everyone, role and member overwrites. */
function effective(guild: string, member: string, { owner, roles, overwrites, held: holds }: PermissionData): bigint {
  const all = (1n << 64n) - 1n;
  if (owner === member) return all;
  const held = new Set([guild, ...holds]);
  let bits = 0n;
  for (const [role, permissions] of roles) if (held.has(role)) bits |= permissions;
  if (bits & (1n << 3n)) return all;
  for (const pick of [(o: Overwrite) => o.type === 0 && o.id === guild,
    (o: Overwrite) => o.type === 0 && o.id !== guild && held.has(o.id),
    (o: Overwrite) => o.type === 1 && o.id === member]) {
    let allow = 0n, deny = 0n;
    for (const overwrite of overwrites.filter(pick)) {
      allow |= BigInt(overwrite.allow);
      deny |= BigInt(overwrite.deny);
    }
    bits = (bits & ~deny) | allow;
  }
  return bits;
}

export default {
  fetch: (request: Request, env: ProbeEnv) => {
    const url = new URL(request.url);
    return request.method === "POST" && url.pathname === "/b3-probe" && !url.search ? probe(request, env) : new Response(null, { status: 404 });
  },
} satisfies ExportedHandler<ProbeEnv>;
