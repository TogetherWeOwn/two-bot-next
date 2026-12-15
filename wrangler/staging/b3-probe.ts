// Staging-only entry for the B3 room-permission probe (music-staging-b3-probe.yml).
// It serves the pinned music source unchanged around three isolating differences:
// - each Durable Object sees a per-run control key, no two-bot binding and an NNTune origin answered here;
// - the player's container is synthetic: a session runs and answers commands, but no process or audio starts;
// - every Discord read the music code makes is recorded, without IDs, so a refusal can be told from absence.
// The only route is POST /b3-probe. Nothing reaches two-bot or NNTune.
import { GuildMusic as Guild, MusicBot as Bot } from "../src/music/index.ts";
import { PLAY_ROUTE, SESSION_ROUTE } from "../src/music/control.ts";
import type { MusicEnv } from "../src/music/guild.ts";

export { Catalogue, ContainerProxy, MusicControl } from "../src/music/index.ts";

type ProbeEnv = MusicEnv & { MUSIC_SMOKE_AUTH?: string; MUSIC_SMOKE_EXPIRES_AT?: string; MUSIC_GUILD_ID?: string };
/** One Discord read: who made it, what it read, and for a voice state the channel it saw (an ID, mapped away before it leaves). */
type Read = { by: "guild" | "player"; read: "voice" | "channel" | "guild" | "member" | "other"; status: number; channel?: string | null };
export type Trace = { reads: Read[]; received: string[] };

const KEY = /^[a-f0-9]{64}$/;
const SNOWFLAKE = /^[1-9][0-9]{16,19}$/;
// The music source accepts only nntune.com origins; this one is answered in-process and never resolved.
const OFFLINE = "https://b3-offline.nntune.com";
/** A synthetic recording the offline NNTune answers with a one-minute track, so an allowed start reaches the player. */
export const PROBE_RECORDING = "00000000-0000-4000-8000-0000000000b3";
const utf8 = new TextEncoder();

const PATCHED = Symbol.for("two-music-b3-probe");
// Reads in this isolate since the last take. Probe calls run one at a time, so each object takes only its own.
const reads: Read[] = [];
let reader: Read["by"] = "guild";

function readKind(path: string): Read["read"] {
  if (/^\/api\/v10\/guilds\/\d+\/voice-states\/\d+$/.test(path)) return "voice";
  if (/^\/api\/v10\/channels\/\d+$/.test(path)) return "channel";
  if (/^\/api\/v10\/guilds\/\d+$/.test(path)) return "guild";
  if (/^\/api\/v10\/guilds\/\d+\/members\/\d+$/.test(path)) return "member";
  return "other";
}

/** Answers the offline NNTune origin in-process and records each Discord read. Installed once per isolate. */
function patchFetch() {
  const upstream = globalThis.fetch as typeof fetch & { [PATCHED]?: true };
  if (upstream[PATCHED]) return;
  const patched: typeof fetch & { [PATCHED]?: true } = async (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin === OFFLINE) {
      return url.pathname === `/v1/tracks/${PROBE_RECORDING}`
        ? Response.json({ mbid: PROBE_RECORDING, title: "B3 probe tone", artist: "TWO Staging", duration_ms: 60_000 })
        : new Response(null, { status: 404 });
    }
    const by = reader;
    const response = await upstream(input, init);
    if (url.origin === "https://discord.com" && (init?.method ?? "GET") === "GET") {
      const read: Read = { by, read: readKind(url.pathname), status: response.status };
      if (read.read === "voice") {
        read.channel = response.status === 200 ? ((await response.clone().json()) as { channel_id?: string | null }).channel_id ?? null : null;
      }
      reads.push(read);
    }
    return response;
  };
  patched[PATCHED] = true;
  globalThis.fetch = patched;
}

export function probeEnv<T extends ProbeEnv>(env: T): T {
  patchFetch();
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
          queueMicrotask(() => {
            runtime.running = false;
            void bot().onStop({ exitCode: 0 });
          });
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
  if (!KEY.test(key) || !SNOWFLAKE.test(guild) || !(Date.now() < expires)) return new Response(null, { status: 404 });
  const supplied = /^Bearer ([a-f0-9]{64})$/.exec(request.headers.get("authorization") ?? "")?.[1];
  if (!supplied || !crypto.subtle.timingSafeEqual(utf8.encode(supplied), utf8.encode(key))) return new Response(null, { status: 401 });
  let input: { channel_id?: unknown; member_id?: unknown; action?: unknown };
  try { input = await request.json(); } catch { return new Response(null, { status: 400 }); }
  const { channel_id, member_id, action } = input;
  if (typeof channel_id !== "string" || !SNOWFLAKE.test(channel_id) || typeof member_id !== "string" || !SNOWFLAKE.test(member_id)
    || typeof action !== "string" || !ACTIONS.includes(action)) {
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
  // IDs stop here: a voice read becomes where the member was relative to this call's room.
  const seen = (channel: string | null | undefined) => channel === channel_id ? "target" : channel ? "elsewhere" : "none";
  return Response.json({ action, status: answer.status, kind, received: trace.received,
    reads: trace.reads.map(({ by, read, status, channel }) => read === "voice" ? { by, read, status, saw: seen(channel) } : { by, read, status }) });
}

export default {
  fetch: (request: Request, env: ProbeEnv) => {
    const url = new URL(request.url);
    return request.method === "POST" && url.pathname === "/b3-probe" && !url.search ? probe(request, env) : new Response(null, { status: 404 });
  },
} satisfies ExportedHandler<ProbeEnv>;
