import { createHash, createHmac, randomBytes } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import type { TestContext } from "node:test";
import { MusicBot } from "../../src/music/bot.ts";
import { PLAY_ROUTE, SESSION_ROUTE } from "../../src/music/control.ts";
import { GuildMusic, type MusicEnv, SETTINGS_ROUTE } from "../../src/music/guild.ts";
import { type Discord, discordAnswer } from "./music-discord.ts";

const KEY = Buffer.alloc(32, 7);

/** A synthetic player container: one room's queue and the commands it took. */
type Player = { channel: string; epoch: number; key: string; marker: string; queue: string[]; played: string[]; paused: boolean; commands: string[] };

/**
 * The real GuildMusic and one real MusicBot per identity, over a synthetic Discord, NNTune catalogue and player containers.
 * Nothing leaves the process: a request to any other address throws.
 */
export function musicRooms(t: TestContext, discord: Discord, samples: string[], pool = 2) {
  const { guild } = discord;
  const time = { now: 1_800_000_000_000 };
  t.mock.method(Date, "now", () => time.now);
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const hooks: { starting?: (() => void) | undefined; reading?: (() => Promise<void>) | undefined } = {};
  const reads: string[] = [];
  const launches: string[] = [];
  const players = new Map<number, Player>();
  t.mock.method(globalThis, "fetch", async (input: string | URL) => {
    const answer = discordAnswer(input, discord);
    if (answer) return answer;
    const { origin, pathname } = new URL(input);
    if (origin !== "https://api.nntune.com") throw Error(`unexpected request to ${origin}`);
    reads.push(pathname);
    await hooks.reading?.();
    const mbid = pathname.split("/").at(-1)!;
    return samples.includes(mbid) ? Response.json({ mbid, title: `Sample ${mbid.at(-1)}`, artist: "Fixture", duration_ms: 60_000 })
      : new Response(null, { status: 404 });
  });

  const answer = (player: Player, init: RequestInit, stopped: () => void): Response => {
    if (new Headers(init.headers).get("x-music-session") !== player.key) return new Response(null, { status: 401 });
    const command = JSON.parse(String(init.body));
    if (command.action === "status") {
      return Response.json({ current: player.queue[0] ?? null, upcoming: player.queue.slice(1), requesters: [], opened_ms: time.now });
    }
    const action = command.action === "card" ? command.button : command.action;
    player.commands.push(command.action === "card" ? `card ${action}` : action);
    if (action === "enqueue") player.queue.push(command.recording_mbid);
    if (action === "pause") player.paused = true;
    if (action === "resume" || action === "play") player.paused = false;
    if (action === "skip") player.played.push(...player.queue.splice(0, 1));
    if (action === "previous") player.queue.unshift(...player.played.splice(-1));
    if (command.action === "stop") {
      player.queue = [];
      stopped();
    }
    return new Response(null, { status: 204 });
  };
  const pending: Promise<unknown>[] = [];
  const build = (identity: number) => {
    const values = new Map<string, unknown>();
    const container = {
      running: false,
      getTcpPort: () => ({ fetch: async (_url: string, init: RequestInit) => answer(players.get(identity)!, init, () => void exit(0)) }),
    };
    const exit = async (exitCode: number) => {
      container.running = false;
      players.delete(identity);
      await bot.onStop({ exitCode });
    };
    const bot = Object.assign(Object.create(MusicBot.prototype), {
      stopped: 0,
      env: { ...tokens, GUILD_MUSIC: { getByName: () => music } },
      ctx: { container, waitUntil: (work: Promise<unknown>) => pending.push(work), storage: {
        get: async (key: string) => values.get(key),
        put: async (key: string | Record<string, unknown>, value?: unknown) => {
          for (const [k, v] of Object.entries(typeof key === "string" ? { [key]: value } : key)) values.set(k, v);
        },
        delete: async (key: string) => values.delete(key),
      } },
      destroy: async () => { container.running = false; players.delete(identity); },
      startAndWaitForPorts: async ({ startOptions: { envVars } }: { startOptions: { envVars: Record<string, string> } }) => {
        const channel = envVars.MUSIC_CHANNEL_ID!;
        launches.push(channel);
        players.set(identity, { channel, epoch: Number(envVars.MUSIC_EPOCH), key: envVars.MUSIC_HEARTBEAT_KEY!, marker: envVars.MUSIC_CARD_MARKER!,
          queue: [], played: [], paused: false, commands: [] });
        container.running = true;
        hooks.starting?.();
      },
    }) as MusicBot;
    return { bot, exit };
  };

  const tokens = Object.fromEntries(Array.from({ length: pool }, (_, index) => [
    [`MUSIC_BOT_TOKEN_${index + 1}`, `token-${index + 1}`], [`MUSIC_BOT_APP_${index + 1}`, `70000000000000000${index + 1}`]]).flat());
  const storage = {
    sql: { exec: (query: string, ...args: (string | number | null)[]) => {
      const rows = db.prepare(query).all(...args);
      return { toArray: () => rows, one: () => rows[0] };
    } },
    transactionSync: <T>(run: () => T) => run(),
    getAlarm: async () => null,
    setAlarm: async () => {},
  };
  const bots = new Map(Array.from({ length: pool }, (_, index) => [index + 1, build(index + 1)]));
  const env = {
    ...tokens, MUSIC_POOL_SIZE: String(pool), MUSIC_GUILD_ID: guild, MUSIC_CONTROL_HMAC: KEY.toString("hex"),
    NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com", NNTUNE_API_KEY: "ntk_fixture",
    GUILD_MUSIC: { idFromName: (name: string) => ({ name }) },
    MUSIC_BOT: { getByName: (name: string) => bots.get(Number(name.split(":")[1]))!.bot },
  } as unknown as MusicEnv;
  const id = { equals: (other: { name: string }) => other.name === guild };
  const start = () => new GuildMusic({ storage, id } as unknown as DurableObjectState, env);
  let music: GuildMusic = start();

  const signed = (target: string, body: object) => {
    const text = JSON.stringify({ guild_id: guild, ...body });
    const number = (value: number) => {
      const bytes = Buffer.alloc(8);
      bytes.writeBigUInt64BE(BigInt(value));
      return bytes;
    };
    const at = Math.floor(time.now / 1000), nonce = randomBytes(16);
    const mac = createHmac("sha256", KEY).update("two-music-control-v1\x01");
    for (const field of ["POST", target]) mac.update(number(Buffer.byteLength(field))).update(field);
    mac.update(createHash("sha256").update(text).digest()).update(number(at)).update(nonce);
    return music.fetch(new Request(`https://two-music.internal${target}`, { method: "POST", body: text,
      headers: { "x-music-timestamp": String(at), "x-music-nonce": nonce.toString("hex"), "x-music-signature": mac.digest("hex") } }));
  };
  const send = async (target: string, window: number, body: object) => {
    const response = await signed(target, { expires_at_ms: time.now + window, ...body });
    return response.status === 200 ? (await response.json() as { kind: string }).kind : response.status;
  };
  let presses = 0;
  return {
    time, hooks, reads, launches, bots, db, players,
    settle: async () => { while (pending.length) await Promise.all(pending.splice(0)); },
    get music() { return music; },
    /** The Worker restarts: only what is stored stays. */
    restart: () => { music = start(); },
    setAutoplay: (autoplay_mode: "off" | "similar" | "radio") => signed(SETTINGS_ROUTE, { autoplay_mode }),
    /** `/music play` from `member`, signed as two-bot signs it: the answer's kind, or its status without one. */
    play: (member_id: string, channel_id: string, recording_mbid: string, extra: object = {}) =>
      send(PLAY_ROUTE, 45_000, { channel_id, member_id, recording_mbid, ...extra }),
    command: (member_id: string, channel_id: string, action: string) => send(SESSION_ROUTE, 8_000, { channel_id, member_id, action }),
    /** `member` presses `button` on the now-playing card of the player in `channel`. */
    press: async (user: string, channel: string, button: string) => {
      const [identity, player] = [...players].find(([, player]) => player.channel === channel)!;
      const message = `80000000000000000${identity}`;
      if (await music.cardBegin(identity, player.epoch, player.marker)) await music.cardSettled(identity, player.epoch, player.marker, message);
      return music.press({ id: String(++presses), until: time.now + 10_000, identity, guild, channel, message, user, roles: [], permissions: "0",
        customId: `twm:${player.marker}:1:${button}` });
    },
    /** Every live player by room: its identity, lease epoch, queue (current first) and pause. */
    rooms: () => Object.fromEntries([...players].map(([identity, { channel, epoch, queue, paused }]) =>
      [channel, { identity, epoch, queue: [...queue], paused }])),
    /** The sample `member` hears: the one its own room's player is sending. */
    hears: (member: string) => [...players.values()].filter((player) => player.channel === discord.voice[member] && !player.paused)
      .flatMap((player) => player.queue.slice(0, 1)),
    commands: (channel: string) => [...players.values()].find((player) => player.channel === channel)?.commands ?? [],
    leases: () => db.prepare("SELECT channel FROM slots WHERE channel IS NOT NULL ORDER BY identity").all().map((row) => row.channel),
  };
}
