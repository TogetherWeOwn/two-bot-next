import { LEASE_MS, type MusicEnv, poolSize, SNOWFLAKE } from "./guild.ts";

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
  const [channel = "", ...extra] = (env.MUSIC_SMOKE_CHANNEL_ID ?? "").split(",");
  if (!SNOWFLAKE.test(guild) || ![channel, ...extra].every((id) => SNOWFLAKE.test(id))) {
    return new Response(null, { status: 503 });
  }
  if (extra.length) {
    const [second, third, fourth] = extra;
    if (extra.length !== 3 || !second || !third || !fourth || new Set([channel, ...extra]).size !== 4 || poolSize(env) !== 3) {
      return new Response(null, { status: 503 });
    }
    const receive = new URL(request.url).searchParams.get("receive");
    if (receive !== null && receive !== "2") return new Response(null, { status: 503 });
    return saturation(env, guild, [channel, second, third], fourth, receive === "2");
  }
  const player = await start(env, guild, channel, true);
  if ("busy" in player) return new Response(null, { status: 409 });
  let receipt: Awaited<ReturnType<typeof player.receipt>> = null;
  let stopped: boolean;
  try {
    receipt = await player.receipt();
  } finally {
    stopped = await player.stop();
  }
  // Keep the receipt raw so the gate can reject duplicate keys.
  const status = !stopped && receipt?.status === 200 ? 502 : receipt?.status ?? 409;
  return Response.json({ receipt: receipt?.body ?? "", stop_confirmed: stopped }, { status });
}

async function start(env: SmokeEnv, guild: string, channel: string, qualification: true | "saturation") {
  const leases = env.GUILD_MUSIC.getByName(guild);
  const grant = await leases.lease(guild, channel);
  if ("busy" in grant) return grant;
  const { identity, epoch } = grant;
  const bot = env.MUSIC_BOT.getByName(`${guild}:${identity}`);
  const renewal = setInterval(() => void leases.renew(identity, epoch).catch(() => {}), RENEW_MS);
  try {
    // A failed launch retires itself; one refused because the epoch is already
    // launched belongs to another request, whose container this one must not stop.
    await bot.launch({ guild, channel, identity, epoch, qualification });
  } catch (error) {
    clearInterval(renewal);
    throw error;
  }
  return { identity, epoch, receipt: () => bot.receipt(epoch), stop: async () => {
    clearInterval(renewal);
    const stopped = await bot.stopAndConfirm(epoch);
    if (stopped) await leases.release(identity, epoch);
    return stopped;
  } };
}

type Player = Exclude<Awaited<ReturnType<typeof start>>, { busy: string[] }>;

async function saturation(env: SmokeEnv, guild: string, rooms: string[], overflow: string, twoReceivers: boolean): Promise<Response> {
  const live = new Set<Player>();
  const refuse = (phase: string) => Response.json({ phase }, { status: 502 });
  const seat = async (channel: string) => {
    const player = await start(env, guild, channel, "saturation");
    if ("busy" in player) throw Error("saturation launch refused");
    live.add(player);
    return player;
  };
  const stop = async (player: Player) => {
    const confirmed = await player.stop();
    if (confirmed) live.delete(player);
    return confirmed;
  };
  try {
    // Reserve in room order for a staffed run so the runner can target S1 and S2
    // before playback. The receipt gate also checks the actual slot and room.
    let players: Player[] = [];
    if (twoReceivers) {
      try {
        for (const room of rooms) players.push(await seat(room));
      } catch {
        return refuse("launch");
      }
    } else {
      const initial = await Promise.allSettled(rooms.map(seat));
      players = initial.flatMap((result) => result.status === "fulfilled" ? [result.value] : []);
    }
    const [first] = players;
    if (!first || new Set(players.map(({ identity }) => identity)).size !== 3) return refuse("launch");
    if (twoReceivers && players.some(({ identity }, i) => identity !== i + 1)) return refuse("room allocation");
    const leases = env.GUILD_MUSIC.getByName(guild);
    const [receipts, full] = await Promise.all([
      Promise.all((twoReceivers ? players.slice(0, 2) : players).map((player) => player.receipt())),
      leases.lease(guild, overflow),
    ]);
    if (!("busy" in full) || full.busy.length !== 3 || !rooms.every((room) => full.busy.includes(room))) {
      return refuse("capacity");
    }
    if (receipts.some((receipt) => receipt?.status !== 200)) return refuse("playback");
    if (!await stop(first)) return refuse("exit");
    const replacement = await seat(overflow);
    if (replacement.identity !== first.identity || replacement.epoch <= first.epoch) return refuse("reassign");
    const replay = twoReceivers ? null : await replacement.receipt();
    if (!twoReceivers && replay?.status !== 200) return refuse("replacement playback");
    const stopped = await Promise.allSettled([...live].map(stop));
    if (!stopped.every((result) => result.status === "fulfilled" && result.value)) return refuse("cleanup");
    const assignedRooms = [...rooms, overflow];
    return Response.json({ fourth_refused: true, exit_confirmed: true,
      sessions: [...players, replacement].map(({ identity, epoch }, i) => ({
        identity, epoch, room: assignedRooms[i], receipt: (i === players.length ? replay : receipts[i])?.body,
      })),
    });
  } finally {
    await Promise.allSettled([...live].map(stop));
  }
}
