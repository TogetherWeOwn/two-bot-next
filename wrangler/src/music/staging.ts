import { LEASE_MS, type MusicEnv, SNOWFLAKE } from "./guild.ts";

export interface SmokeEnv extends MusicEnv {
  /** Set only by deploy-music-staging, fresh per run; absent everywhere else. */
  MUSIC_SMOKE_AUTH?: string;
  /** Epoch milliseconds after which the key opens nothing; 0 disarms it. */
  MUSIC_SMOKE_EXPIRES_AT?: string;
  MUSIC_SMOKE_CHANNEL_ID?: string;
}

const KEY = /^[a-f0-9]{64}$/;
// The synthetic player sends no heartbeats, so this request renews its own lease.
export const RENEW_MS = LEASE_MS / 3;
const utf8 = new TextEncoder();

/** Whether this request is for the keyed qualification smoke; nothing else reaches it. */
export function isSmoke(request: Request): boolean {
  return new URL(request.url).pathname === "/smoke";
}

/**
 * One staging qualification join through the real lease path: lease, launch,
 * the container's playback receipt, then stop-and-confirm before release.
 * Without a live MUSIC_SMOKE_AUTH it answers 404 and starts nothing.
 * Only this request's own launch is stopped; every answer reports `stop_confirmed`.
 */
export async function smoke(request: Request, env: SmokeEnv): Promise<Response> {
  const expected = env.MUSIC_SMOKE_AUTH ?? "";
  const expires = env.MUSIC_SMOKE_EXPIRES_AT ?? "";
  // Only a finite millisecond deadline arms the key; "Infinity" or junk never does.
  const live = /^[1-9]\d{0,15}$/.test(expires) && Date.now() < Number(expires);
  if (!live || !KEY.test(expected) || request.method !== "POST" || !isSmoke(request)) {
    return new Response(null, { status: 404 });
  }
  const supplied = /^Bearer ([a-f0-9]{64})$/.exec(request.headers.get("authorization") ?? "")?.[1];
  if (!supplied || !crypto.subtle.timingSafeEqual(utf8.encode(supplied), utf8.encode(expected))) {
    return new Response(null, { status: 401 });
  }
  const guild = env.MUSIC_GUILD_ID ?? "";
  const channel = env.MUSIC_SMOKE_CHANNEL_ID ?? "";
  if (!SNOWFLAKE.test(guild) || !SNOWFLAKE.test(channel)) return new Response(null, { status: 503 });
  const leases = env.GUILD_MUSIC.getByName(guild);
  const grant = await leases.lease(guild, channel);
  if ("busy" in grant) return new Response(null, { status: 409 });
  const bot = env.MUSIC_BOT.getByName(`${guild}:${grant.identity}`);
  const renewal = setInterval(() => void leases.renew(grant.identity, grant.epoch).catch(() => {}), RENEW_MS);
  let body = "";
  let [status, stopped] = [409, false];
  try {
    // A failed launch retires itself; one refused because the epoch is already
    // launched belongs to another request, whose container this one must not stop.
    await bot.launch({ guild, channel, ...grant, qualification: true });
  } catch (error) {
    clearInterval(renewal);
    throw error;
  }
  try {
    const receipt = await bot.receipt(grant.epoch);
    if (receipt) [body, status] = [receipt.body, receipt.status];
  } finally {
    clearInterval(renewal);
    stopped = await bot.stopAndConfirm(grant.epoch);
    if (stopped) await leases.release(grant.identity, grant.epoch);
    else if (status === 200) status = 502;
  }
  // The container's receipt travels as its raw text: JSON.parse would collapse duplicate
  // keys, so only the gate's strict decoder (scripts/ci/music_gate.py) reads it.
  return Response.json({ receipt: body, stop_confirmed: stopped }, { status });
}
