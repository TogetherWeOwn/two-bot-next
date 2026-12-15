// Staging-only entry for the B3 room-permission probe (music-staging-b3-probe.yml).
// It serves the pinned music source unchanged, with two differences that keep the run
// isolated: each Durable Object sees a per-run control key and an NNTune origin the probe
// answers itself, and the only route is POST /b3-probe. Nothing reaches two-bot or NNTune.
import { GuildMusic as Guild, MusicBot as Bot } from "../src/music/index.ts";
import { PLAY_ROUTE, SESSION_ROUTE } from "../src/music/control.ts";
import type { MusicEnv } from "../src/music/guild.ts";

export { Catalogue, ContainerProxy, MusicControl } from "../src/music/index.ts";

type ProbeEnv = MusicEnv & { MUSIC_SMOKE_AUTH?: string; MUSIC_SMOKE_EXPIRES_AT?: string; MUSIC_GUILD_ID?: string };

const KEY = /^[a-f0-9]{64}$/;
const SNOWFLAKE = /^[1-9][0-9]{16,19}$/;
// The music source accepts only nntune.com origins; this one is answered in-process and never resolved.
const OFFLINE = "https://b3-offline.nntune.com";
/** Any well-formed recording: the probe answers the NNTune lookup itself, so an allowed start stops at metadata (422). */
export const PROBE_RECORDING = "00000000-0000-4000-8000-0000000000b3";
const utf8 = new TextEncoder();

const OFFLINE_ANSWER = Symbol.for("two-music-b3-offline");

/** Answers the unreachable NNTune origin in-process with 404, so an allowed start ends at "not found" (422) with no network call. */
function offlineNntune() {
  const upstream = globalThis.fetch as typeof fetch & { [OFFLINE_ANSWER]?: true };
  if (upstream[OFFLINE_ANSWER]) return;
  const answer: typeof fetch & { [OFFLINE_ANSWER]?: true } = (input, init) =>
    new URL(input instanceof Request ? input.url : input).origin === OFFLINE ? Promise.resolve(new Response(null, { status: 404 })) : upstream(input, init);
  answer[OFFLINE_ANSWER] = true;
  globalThis.fetch = answer;
}

export function probeEnv<T extends ProbeEnv>(env: T): T {
  offlineNntune();
  return { ...env, MUSIC_CONTROL_HMAC: env.MUSIC_SMOKE_AUTH, TWO_BOT: undefined, LISTENBRAINZ_TOKEN: undefined,
    NNTUNE_API_BASE: OFFLINE, NNTUNE_STREAM_ORIGIN: OFFLINE, NNTUNE_API_KEY: "ntk_b3probe",
    NNTUNE_ACCESS_CLIENT_ID: undefined, NNTUNE_ACCESS_CLIENT_SECRET: undefined };
}

export class GuildMusic extends Guild {
  constructor(ctx: DurableObjectState, env: ProbeEnv) {
    super(ctx, probeEnv(env));
  }
}

export class MusicBot extends Bot {
  constructor(ctx: DurableObjectState<{}>, env: ProbeEnv) {
    super(ctx, probeEnv(env));
  }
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

/** One direct test call: a play or a control from `member_id` in `channel_id`, as two-bot would sign it. */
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
    || !(action === "play" || action === "resume" || action === "previous" || action === "pause" || action === "skip" || action === "stop")) {
    return new Response(null, { status: 400 });
  }
  const play = action === "play";
  const path = play ? PLAY_ROUTE : SESSION_ROUTE;
  const body = utf8.encode(JSON.stringify({ guild_id: guild, channel_id, member_id, expires_at_ms: Date.now() + 8_000,
    ...(play ? { recording_mbid: PROBE_RECORDING } : { action }) }));
  const answer = await env.GUILD_MUSIC.getByName(guild).fetch(new Request(`https://two-music.internal${path}`,
    { method: "POST", body, headers: await signed(key, path, body) }));
  const kind = answer.headers.get("content-type")?.includes("json") ? ((await answer.json()) as { kind?: string }).kind ?? null : null;
  return Response.json({ action, status: answer.status, kind });
}

export default {
  fetch: (request: Request, env: ProbeEnv) => {
    const url = new URL(request.url);
    return request.method === "POST" && url.pathname === "/b3-probe" && !url.search ? probe(request, env) : new Response(null, { status: 404 });
  },
} satisfies ExportedHandler<ProbeEnv>;
