// Staging-only entry for the B3 room-permission probe (music-staging-b3-probe.yml).
// It serves the pinned music source unchanged around three isolating differences:
// - each Durable Object sees a per-run control key, no two-bot binding and an NNTune origin answered here;
// - the player's container is synthetic: a session runs and answers commands, but no process or audio starts;
// - every Discord read the music code makes is recorded with the identity that made it and what Discord answered.
// Recorded reads hold IDs only inside this Worker; the /b3-probe handler turns them into evidence about the call's
// own member, room and guild, and computes the permissions those reads imply, before anything leaves.
// The only route is POST /b3-probe. Nothing reaches two-bot or NNTune.
import { GuildMusic as Guild, MusicBot as Bot } from "../src/music/index.ts";
import { PLAY_ROUTE, SESSION_ROUTE } from "../src/music/control.ts";
import type { MusicEnv } from "../src/music/guild.ts";

export { Catalogue, ContainerProxy, MusicControl } from "../src/music/index.ts";

type ProbeEnv = MusicEnv & { MUSIC_SMOKE_AUTH?: string; MUSIC_SMOKE_EXPIRES_AT?: string; MUSIC_GUILD_ID?: string };
type Kind = "voice" | "channel" | "guild" | "member" | "other";
/** One Discord read as made inside this Worker: who made it, with which identity, the object it named and what came back. */
type Read = { by: "guild" | "player"; read: Kind; as: "player" | "other"; status: number; id: string; body: Record<string, unknown> | null };
export type Trace = { reads: Read[]; received: string[] };
const MUSIC_BITS = { view_channel: 1n << 10n, connect: 1n << 20n, use_application_commands: 1n << 31n };

const KEY = /^[a-f0-9]{64}$/;
const SNOWFLAKE = /^[1-9][0-9]{16,19}$/;
const ID = /^[1-9][0-9]{0,19}$/;
/** A Discord ID: digits without a leading zero, below 2^64. A snowflake is also 17 to 20 digits long. */
const id = (value: unknown): value is string => typeof value === "string" && ID.test(value) && BigInt(value) < 1n << 64n;
const snowflake = (value: unknown): value is string => id(value) && SNOWFLAKE.test(value);
const BITS = /^[0-9]+$/;
const NONCE = /^[a-f0-9]{32}$/;
// The music source accepts only nntune.com origins; this one is answered in-process and never resolved.
const OFFLINE = "https://b3-offline.nntune.com";
/** A synthetic recording the offline NNTune answers with a one-minute track, so an allowed start reaches the player. */
export const PROBE_RECORDING = "00000000-0000-4000-8000-0000000000b3";
const utf8 = new TextEncoder();

// The fetch this module installed, so a second probeEnv in the same isolate leaves it in place.
let installed: typeof fetch | undefined;
// Reads in this isolate since the last take. Probe calls run one at a time, so each object takes only its own.
const reads: Read[] = [];
let reader: Read["by"] = "guild";
// The player identity's Authorization header, so a read can be attributed without the token leaving this isolate.
let playerAuthorization: string | undefined;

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
      return url.pathname === `/v1/tracks/${PROBE_RECORDING}`
        ? Response.json({ mbid: PROBE_RECORDING, title: "B3 probe tone", artist: "TWO Staging", duration_ms: 60_000 })
        : new Response(null, { status: 404 });
    }
    const by = reader;
    const response = await upstream(input, init);
    if (url.origin === "https://discord.com" && (init?.method ?? "GET") === "GET") {
      const read = readKind(url.pathname);
      const authorization = new Headers(input instanceof Request ? input.headers : init?.headers).get("authorization");
      reads.push({ by, read, status: response.status, as: authorization !== null && authorization === playerAuthorization ? "player" : "other",
        id: url.pathname.split("/").at(-1) ?? "", body: await fields(read, response) });
    }
    return response;
  };
  installed = patched;
  globalThis.fetch = patched;
}

export function probeEnv<T extends ProbeEnv>(env: T): T {
  patchFetch();
  playerAuthorization = env.MUSIC_BOT_TOKEN_1 ? `Bot ${env.MUSIC_BOT_TOKEN_1}` : undefined;
  return { ...env, MUSIC_CONTROL_HMAC: env.MUSIC_SMOKE_AUTH, TWO_BOT: undefined, LISTENBRAINZ_TOKEN: undefined,
    NNTUNE_API_BASE: OFFLINE, NNTUNE_STREAM_ORIGIN: OFFLINE, NNTUNE_API_KEY: "ntk_b3probe",
    NNTUNE_ACCESS_CLIENT_ID: undefined, NNTUNE_ACCESS_CLIENT_SECRET: undefined,
    MUSIC_BOT_APP_1: undefined, MUSIC_BOT_APP_2: undefined, MUSIC_BOT_APP_3: undefined, MUSIC_HISTORY: undefined };
}

export class GuildMusic extends Guild {
  constructor(ctx: DurableObjectState, env: ProbeEnv) {
    super(ctx, probeEnv(env));
  }

  /** The pinned handler's answer, with the reads it and the player made and the commands the player received. */
  override async fetch(request: Request): Promise<Response> {
    reads.length = 0;
    reader = "guild";
    const answer = await super.fetch(request);
    const own = reads.splice(0);
    const guild = (this.env as ProbeEnv).MUSIC_GUILD_ID ?? "";
    const player = await (this.env.MUSIC_BOT.getByName(`${guild}:1`) as unknown as { take(): Promise<Trace> }).take();
    const trace: Trace = { reads: [...own, ...player.reads], received: player.received };
    const headers = new Headers(answer.headers);
    headers.set("x-b3-trace", JSON.stringify(trace));
    return new Response(answer.body, { status: answer.status, headers });
  }
}

export class MusicBot extends Bot {
  #received: string[] = [];
  #reads: Read[] = [];
  // The release a synthetic stop starts, as the real container's exit would. A take waits for it, so the answer to a stop
  // leaves the guild slot released and the next call sees the session over.
  stopping: Promise<unknown> = Promise.resolve();

  constructor(ctx: DurableObjectState<{}>, env: ProbeEnv) {
    const holder: { bot?: MusicBot } = {};
    const runtime = synthetic(() => holder.bot!);
    super(new Proxy(ctx, {
      get: (target, name) => {
        if (name === "container") return runtime;
        const value = Reflect.get(target, name, target);
        return typeof value === "function" ? value.bind(target) : value;
      },
    }), probeEnv(env));
    holder.bot = this;
    // The SDK's start would wait on a real process; the synthetic one is up at once.
    this.startAndWaitForPorts = (async () => { runtime.running = true; }) as Bot["startAndWaitForPorts"];
  }

  /** Commands the synthetic player received and the reads this object made since the last take. */
  async take(): Promise<Trace> {
    await this.stopping;
    const trace = { reads: [...this.#reads, ...reads.splice(0).map((read) => ({ ...read, by: "player" as const }))], received: this.#received };
    this.#reads = [];
    this.#received = [];
    return trace;
  }

  received(action: string) {
    this.#received.push(action);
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
    signal: () => { runtime.running = false; },
    destroy: async () => { runtime.running = false; },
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

/** One direct test call: a play or a control from `member_id` in `channel_id`, signed as two-bot would sign it. */
async function probe(request: Request, env: ProbeEnv): Promise<Response> {
  const key = env.MUSIC_SMOKE_AUTH ?? "", guild = env.MUSIC_GUILD_ID ?? "";
  const expires = Number(env.MUSIC_SMOKE_EXPIRES_AT ?? "");
  if (!KEY.test(key) || !snowflake(guild) || !(Date.now() < expires)) return new Response(null, { status: 404 });
  const supplied = /^Bearer ([a-f0-9]{64})$/.exec(request.headers.get("authorization") ?? "")?.[1];
  if (!supplied || !crypto.subtle.timingSafeEqual(utf8.encode(supplied), utf8.encode(key))) return new Response(null, { status: 401 });
  let input: { channel_id?: unknown; member_id?: unknown; action?: unknown; nonce?: unknown } | null;
  try { input = await request.json(); } catch { return new Response(null, { status: 400 }); }
  if (typeof input !== "object" || input === null) return new Response(null, { status: 400 });
  const { channel_id, member_id, action, nonce } = input;
  if (!snowflake(channel_id) || !snowflake(member_id)
    || typeof action !== "string" || !ACTIONS.includes(action) || typeof nonce !== "string" || !NONCE.test(nonce)) {
    return new Response(null, { status: 400 });
  }
  const play = action === "play";
  const path = play ? PLAY_ROUTE : SESSION_ROUTE;
  const body = utf8.encode(JSON.stringify({ guild_id: guild, channel_id, member_id, expires_at_ms: Date.now() + 8_000,
    ...(play ? { recording_mbid: PROBE_RECORDING } : { action }) }));
  const answer = await env.GUILD_MUSIC.getByName(guild).fetch(new Request(`https://two-music.internal${path}`,
    { method: "POST", body, headers: await signed(key, path, body) }));
  const trace = JSON.parse(answer.headers.get("x-b3-trace") ?? '{"reads":[],"received":[]}') as Trace;
  const kind = answer.headers.get("content-type")?.includes("json") ? ((await answer.json()) as { kind?: string }).kind ?? null : null;
  // The request echoed back, so the runner can tell this answer is for the call it made and no other.
  return Response.json({ request: { action, channel_id, member_id, guild_id: guild, nonce }, status: answer.status, kind,
    received: trace.received, ...evidence(trace.reads, guild, channel_id, member_id) });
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
