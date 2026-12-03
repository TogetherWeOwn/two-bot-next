import { type MusicEnv, SNOWFLAKE } from "./guild.ts";

export interface SmokeEnv extends MusicEnv {
  /** Set only by deploy-music-staging, fresh per run; absent everywhere else. */
  MUSIC_SMOKE_AUTH?: string;
  MUSIC_SMOKE_CHANNEL_ID?: string;
}

const KEY = /^[a-f0-9]{64}$/;
const utf8 = new TextEncoder();

/**
 * One staging qualification join through the real lease path: lease, launch,
 * the container's playback receipt, then stop-and-confirm before release.
 * Without MUSIC_SMOKE_AUTH the Worker's public origin answers 404 to everything.
 */
export async function smoke(request: Request, env: SmokeEnv): Promise<Response> {
  const expected = env.MUSIC_SMOKE_AUTH ?? "";
  if (!KEY.test(expected) || request.method !== "POST" || new URL(request.url).pathname !== "/smoke") {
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
  try {
    await bot.launch({ guild, channel, ...grant });
    const receipt = await bot.fetch("http://container/receipt");
    if (receipt.headers.get("x-music-epoch") !== String(grant.epoch)) {
      await receipt.body?.cancel();
      return new Response(null, { status: 409 });
    }
    return new Response(await receipt.text(), { status: receipt.status, headers: { "content-type": "application/json" } });
  } finally {
    if (await bot.stopAndConfirm(grant.epoch)) await leases.release(grant.identity, grant.epoch);
  }
}
