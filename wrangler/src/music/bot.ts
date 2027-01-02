import { Container } from "@cloudflare/containers";
import { MUSIC_HOST, permissionUnverified, startRefusal } from "../music-bridge.ts";
import { AUTOPLAY_TURN_MS, ENDED, FREED, type MusicEnv, type MusicSettings, notListening, notPermitted, SNOWFLAKE, STALE, START_CHECK_MS,
  UNAVAILABLE } from "./guild.ts";
import { control, NEEDS_HISTORY, type Press, type PressResult } from "./interactions.ts";
import { boundedBody, playerCommand, readBody, type PlayerCommand } from "./control.ts";
import { lyricsEnabled, readPosition } from "./lyrics.ts";
import { autoplayCandidates, eligibleVoice, humansPresent, musicCommandId, privateJson, readback } from "./autoplay.ts";
import { type LiveHint, nntuneContainerEnv, nntunePlaybackSession } from "./nntune.ts";
import { cardEnv, cardUpdate } from "./card.ts";
import type { HistorySong } from "./history.ts";
import { playbackReport } from "./listen.ts";
import { hasListenBrainzToken } from "./scrobbler.ts";
import { musicRefusal } from "./permissions.ts";

const SESSION = "session";
const NOTHING_PLAYING = "Nothing is playing.";
const FENCE = "fence";
const QUALIFICATION_START_MS = 45_000;
const RECEIPT_MS = 125_000;
const soakSeconds = (env: MusicEnv) => {
  const seconds = Number(env.MUSIC_SOAK_SECONDS);
  return Number.isInteger(seconds) && seconds > 0 && seconds <= 900 ? seconds : 0;
};
const RESUME_BYTES = 256 * 1024;
/** The songs that can wait in a player. */
const MAX_UPCOMING = 100;
const START_RETRY_RESERVE_MS = 3_000;
const START_RETRY_MIN_MS = 10_000;

type Session = { guild: string; channel: string; identity: number; epoch: number; qualification?: true | "saturation" };
type CardLook = { accent: "cover" | "off"; art: "small" | "large" };
const DEFAULT_LOOK: CardLook = { accent: "cover", art: "small" };
const cardLook = (guild: { settings(): Promise<MusicSettings> }): Promise<CardLook | undefined> => guild.settings()
  .then(({ accent, small_art }) => ({ accent, art: small_art ? "small" as const : "large" as const }), () => undefined);
type Stored = Session & { key: string; phase: "starting" | "running" | "retiring" };
type Enqueue = { action: "enqueue"; recording_mbid: string; duration_ms: number; requester: string; play_next?: true; requested_at_ms?: number;
  live?: LiveHint };
/** The saved queues still to come back, each as its `opened_ms` and its songs, and for how long they can. */
export type Awaited = { saves: [number, number][]; ms: number };
/** What a player tells of its queue. */
type Told = { current: string | null; upcoming: string[]; opened_ms: number; restored?: number[] };
export type EnqueueRefusal = "already_queued" | "queue_full";
type RemoveMine = Extract<PlayerCommand, { action: "remove_mine" }>;
type Join = { action: "join" };
type ContainerCommand = Enqueue | Join | Exclude<PlayerCommand, RemoveMine> | (RemoveMine & { requester: string });

/** 403 unless `member` is in `channel` now, 503 when Discord can't say. */
async function absent(token: string, guild: string, channel: string, member: string, limit: number): Promise<403 | 503 | undefined> {
  const read = AbortSignal.timeout(Math.min(limit, 3_000));
  try {
    const voice = await fetch(`https://discord.com/api/v10/guilds/${guild}/voice-states/${member}`, {
      headers: { authorization: `Bot ${token}` }, redirect: "manual", signal: read,
    });
    const data = voice.ok ? await boundedBody(voice, 4096, read) : undefined;
    if (!voice.ok) void voice.body?.cancel().catch(() => {});
    if (!data || read.aborted) return voice.status === 404 ? 403 : 503;
    const state = JSON.parse(new TextDecoder().decode(data));
    return state?.user_id !== member || state.channel_id !== channel ? 403 : undefined;
  } catch {
    return 503;
  }
}

/**
 * Presence and permission, read together after the last wait before a start goes to the player: [presence, permission].
 * Discord can't check and start in one step, so a move or a lost permission after these answers still starts.
 */
const startRefusals = (token: string, guild: string, channel: string, member: string, limit: number) => Promise.all([
  absent(token, guild, channel, member, limit),
  musicRefusal(token, guild, channel, member, AbortSignal.timeout(Math.min(limit, START_CHECK_MS))),
]);

async function containerRequest(request: Request, env: MusicEnv, ctx: { containerId: string }): Promise<Response> {
  const raw = request.headers.get("x-music-epoch") ?? "";
  const key = request.headers.get("x-music-session") ?? "";
  const { pathname, search } = new URL(request.url);
  if (request.method !== "POST" || search || !["/heartbeat", "/occupancy", "/card", "/listen", "/resume", "/autoplay", "/autoplay/revision", "/autoplay/candidates", "/autoplay/similar"].includes(pathname)
    || !/^[1-9]\d{0,15}$/.test(raw) || !/^[0-9a-f]{32}$/.test(key)) return new Response(null, { status: 400 });
  const bot = env.MUSIC_BOT.get(env.MUSIC_BOT.idFromString(ctx.containerId));
  if (pathname === "/card") return bot.publishCard(Number(raw), key, request);
  if (pathname === "/listen") return bot.reportPlayback(Number(raw), key, request);
  if (pathname === "/occupancy") return bot.occupancy(Number(raw), key);
  if (pathname === "/resume") return bot.checkpoint(Number(raw), key, request);
  if (pathname.startsWith("/autoplay")) return bot.confirmAutoplay(Number(raw), key, request);
  const beat = await bot.heartbeat(Number(raw), key, request.headers.get("x-music-card") === "1");
  return new Response(null, { status: beat ? 204 : 409,
    headers: typeof beat === "object" ? { "x-music-card-accent": beat.accent, "x-music-card-art": beat.art } : {} });
}

export class MusicBot extends Container<MusicEnv> {
  override defaultPort = 8080;
  override sleepAfter = "5m";
  override enableInternet = true;
  override interceptHttps = true;
  private launching: Promise<unknown> | undefined;
  private admitting = false;
  private commandLaunch: { epoch: number; ready: Promise<void> } | undefined;
  private stopped = 0;
  /** The session a member's start launched, until the player may have taken a song, a Join or a saved queue. A refused start must not leave it running. */
  private unused: Session | undefined;
  /** Starts and saved queues now waiting on this player. */
  private starts: number | undefined;
  /** The player that a refused start is freeing, or freed last. */
  private freeing: { epoch: number; done: Promise<void> } | undefined;
  /** Settles once a Start Autoplay that is waiting on this player has turned radio on or was refused. */
  private autoplayStart: { epoch: number; done: Promise<unknown> } | undefined;
  /** Epoch and reason of the refusal just before this write, so a run of the same one is logged once. Any accepted write clears it. */
  private refusedSave: string | undefined;

  static {
    this.outboundByHost = { [MUSIC_HOST]: containerRequest };
  }

  /**
   * workerd serves every prototype method on the chain over RPC, including the SDK's
   * `destroy`, `start`, `allowHost`, `schedule` and `containerFetch`. It refuses own
   * instance properties, so each inherited SDK member is copied onto the instance:
   * the SDK and this class still call it, and a stub holder cannot. Only `alarm`,
   * the runtime's alarm handler, stays inherited.
   */
  constructor(ctx: DurableObjectState<{}>, env: MusicEnv) {
    super(ctx, env);
    for (const name of Object.getOwnPropertyNames(Container.prototype)) {
      if (name === "constructor" || name === "alarm" || Object.hasOwn(MusicBot.prototype, name)) continue;
      Object.defineProperty(this, name, Object.getOwnPropertyDescriptor(Container.prototype, name)!);
    }
  }

  /** The SDK's fetch would start a container with no lease; nothing routes requests here. */
  override async fetch(): Promise<Response> {
    return new Response(null, { status: 404 });
  }

  static #session(bot: MusicBot) {
    return bot.ctx.storage.get<Stored & { cardMarker?: string }>(SESSION);
  }

  async launch(session: Session, deadline?: number): Promise<void> {
    if (this.admitting) throw Error("launch already in progress");
    this.admitting = true;
    this.unused = undefined;
    try { await MusicBot.#launch(this, session, deadline); }
    finally { this.admitting = false; }
  }

  static async #launch(bot: MusicBot, session: Session, deadline?: number): Promise<void> {
    const token = bot.env[`MUSIC_BOT_TOKEN_${session.identity}`];
    if (!token || !SNOWFLAKE.test(session.guild) || !SNOWFLAKE.test(session.channel)) throw RangeError("invalid session");
    const card = session.qualification ? undefined : cardEnv(bot.env, session.identity);
    const look = card ? await cardLook(bot.env.GUILD_MUSIC.getByName(session.guild)) ?? DEFAULT_LOOK : DEFAULT_LOOK;
    const play = card ? await musicCommandId(bot.env, session.guild) : undefined;
    const nntune: Record<string, string> = session.qualification ? {} : nntuneContainerEnv(bot.env);
    const app = bot.env[`MUSIC_BOT_APP_${session.identity}`];
    if (nntune.NNTUNE_API_KEY && app && SNOWFLAKE.test(app)) {
      nntune.NNTUNE_PLAYBACK_SESSION_ID = await nntunePlaybackSession(nntune.NNTUNE_API_KEY, app, session.guild);
    }
    if ((await bot.ctx.storage.get<number>(FENCE) ?? 0) >= session.epoch || bot.stopped >= session.epoch) throw RangeError("stale epoch");
    if (!bot.launching && bot.ctx.container?.running && !await MusicBot.#session(bot)) await bot.destroy();
    if (bot.launching || bot.ctx.container?.running) throw Error("previous container still running");
    const key = [...crypto.getRandomValues(new Uint8Array(16))].map((byte) => byte.toString(16).padStart(2, "0")).join("");
    const launch = { ...session, key, ...(card ? { cardMarker: card.MUSIC_CARD_MARKER } : {}) };
    await bot.ctx.storage.put({ [FENCE]: session.epoch, [SESSION]: { ...launch, phase: "starting" } });
    if (bot.stopped >= session.epoch) {
      await MusicBot.#retire(bot, session);
      throw Error("stopped during launch");
    }
    const start = (cancellationOptions?: object) => bot.startAndWaitForPorts({
      ...(cancellationOptions ? { cancellationOptions } : session.qualification ? { cancellationOptions: {
        instanceGetTimeoutMS: 40_000,
        // SDK 0.3.7 subtracts allocation polls from the port-readiness poll budget.
        portReadyTimeoutMS: 50_000,
        abort: AbortSignal.timeout(QUALIFICATION_START_MS),
      } } : {}),
      startOptions: { envVars: {
        ...(card ? { ...card, MUSIC_CARD_ACCENT: look.accent, MUSIC_CARD_ART: look.art } : {}),
        ...(play ? { MUSIC_COMMAND_ID: play } : {}),
        ...(!session.qualification && hasListenBrainzToken(bot.env) ? { MUSIC_SCROBBLE: "1" } : {}),
        ...(!session.qualification && bot.env.MUSIC_HISTORY === "1" ? { MUSIC_HISTORY: "1" } : {}),
        MUSIC_DISCORD_TOKEN: token, MUSIC_GUILD_ID: session.guild, MUSIC_CHANNEL_ID: session.channel,
        MUSIC_EPOCH: String(session.epoch), MUSIC_HEARTBEAT_KEY: key, MUSIC_IDENTITY: String(session.identity),
        ...(session.qualification === true && soakSeconds(bot.env) ? { MUSIC_SOAK_SECONDS: String(soakSeconds(bot.env)) } : {}),
        ...nntune,
        ...(session.qualification ? { MUSIC_QUALIFICATION: session.qualification === true ? "1" : session.qualification } : {}),
      } },
    });
    const run = (async () => {
      try {
        await start();
      } catch (error) {
        const left = () => deadline === undefined || !Number.isSafeInteger(deadline) || session.qualification ? 0 : deadline - Date.now();
        if (left() < START_RETRY_MIN_MS || bot.stopped >= session.epoch
          || (await bot.ctx.storage.get<number>(FENCE) ?? 0) !== session.epoch) throw error;
        await bot.destroy().catch(() => {});
        if (bot.ctx.container?.running || bot.stopped >= session.epoch || left() < START_RETRY_MIN_MS) throw error;
        await start({ abort: AbortSignal.timeout(left() - START_RETRY_RESERVE_MS) });
      }
    })();
    bot.launching = run.catch(() => {});
    try {
      await run;
    } catch (error) {
      await MusicBot.#retire(bot, session);
      throw error;
    } finally {
      bot.launching = undefined;
    }
    if (bot.stopped >= session.epoch) {
      await MusicBot.#retire(bot, session);
      throw Error("stopped during launch");
    }
    await bot.ctx.storage.put(SESSION, { ...launch, phase: "running" });
  }

  /** Runs what may fill the player. If a member's start launched it and it took nothing, the last to give up frees it. */
  static async #start<T>(bot: MusicBot, epoch: number, run: () => Promise<T>): Promise<T | typeof FREED> {
    if (bot.freeing?.epoch === epoch) {
      await bot.freeing.done;
      return FREED;
    }
    bot.starts = (bot.starts ?? 0) + 1;
    try { return await run(); } finally {
      bot.starts--;
      const { unused } = bot;
      if (unused && !bot.starts) {
        bot.unused = undefined;
        if (bot.stopped < unused.epoch) {
          const done = MusicBot.#retire(bot, unused).catch(() => {});
          bot.freeing = { epoch: unused.epoch, done };
          bot.ctx.waitUntil(done);
        }
      }
    }
  }

  async enqueue(room: Session, member: string, recording: string, duration: number, expires: number, playNext = false,
    requested_at_ms?: number, live?: LiveHint, awaited?: Awaited): Promise<number | EnqueueRefusal | "permission_unverified" | typeof FREED> {
    const { guild, channel, epoch, identity } = room;
    const token = this.env[`MUSIC_BOT_TOKEN_${identity}`];
    if (!token || ![guild, channel, member].every((id) => typeof id === "string" && SNOWFLAKE.test(id))
      || !Number.isSafeInteger(epoch) || epoch <= 0 || !Number.isSafeInteger(expires)) return 400;
    return MusicBot.#start(this, room.epoch, async () => {
      if (!await MusicBot.#awake(this, room, expires, true)) return 409;
      if (awaited) {
        // An older player keeps no places free, so the queue that comes back would push songs out.
        const told = await MusicBot.#told(this, room, expires);
        if (!told) return 503;
        const songs = awaited.saves.reduce((sum, [opened, count]) => sum + (opened === told.opened_ms ? 0 : count), 0);
        if (!told.restored && told.upcoming.length + (told.current ? 1 : 0) + songs > MAX_UPCOMING) {
          MusicBot.#needed(this, epoch);
          return "queue_full";
        }
      }
      const response = await MusicBot.#playerCommand(this, room, member,
        { action: "enqueue", recording_mbid: recording, duration_ms: duration, requester: member,
          ...(requested_at_ms === undefined ? {} : { requested_at_ms }),
          ...(live && { live }),
          ...(playNext && { play_next: true }) }, expires, awaited);
      void response.body?.cancel().catch(() => {});
      if (permissionUnverified(response)) return "permission_unverified";
      const refusal = response.headers.get("x-music-enqueue-result");
      if (response.status === 200 && refusal === "already_queued" || response.status === 409 && refusal === "queue_full") return refusal;
      return [204, 403, 408, 409].includes(response.status) ? response.status : 503;
    });
  }

  /** `autoplay` is the count of staff choices a Start Autoplay read: radio goes on only once the player took the Join. */
  async join(room: Session, member: string, expires: number, autoplay?: number): Promise<number | typeof FREED> {
    const joining = MusicBot.#start(this, room.epoch, async () => {
      if (!await MusicBot.#awake(this, room, expires, true)) return 409;
      const response = await MusicBot.#playerCommand(this, room, member, { action: "join" }, expires);
      void response.body?.cancel().catch(() => {});
      if (response.status === 204 && autoplay !== undefined) {
        await this.env.GUILD_MUSIC.getByName(room.guild).startAutoplay(room.guild, autoplay).catch(() => {});
      }
      return response.status;
    });
    if (autoplay !== undefined) this.autoplayStart = { epoch: room.epoch, done: joining.catch(() => {}) };
    return joining;
  }

  async restore(room: Session, state: string, expires: number): Promise<number> {
    const answer = await MusicBot.#start(this, room.epoch, async () => {
      if (!await MusicBot.#awake(this, room, expires)) return 409;
      const response = await MusicBot.#sendCommand(this, room, state, expires);
      void response.body?.cancel().catch(() => {});
      return response.status;
    });
    return answer === FREED ? 409 : answer;
  }

  /** The player's `opened_ms`, and the saved queues it took. An older player does not tell those: it takes only the first,
   * answers 204 to every other, and has the first one's `opened_ms` from then on. */
  async restored(room: Session, expires: number): Promise<Told | undefined> {
    const told = await MusicBot.#start(this, room.epoch, async () =>
      await MusicBot.#awake(this, room, expires) ? MusicBot.#told(this, room, expires) : undefined);
    return told === FREED ? undefined : told;
  }

  static async #told(bot: MusicBot, room: Session, expires: number): Promise<Told | undefined> {
    const response = await MusicBot.#sendCommand(bot, room, { action: "status" }, expires);
    if (response.status !== 200) return void response.body?.cancel().catch(() => {});
    const body = await boundedBody(response, 8_192, AbortSignal.timeout(2_000));
    return body && JSON.parse(new TextDecoder().decode(body));
  }

  static async #awake(bot: MusicBot, room: Session, expires: number, start = false): Promise<boolean> {
    const { epoch } = room;
    const current = await MusicBot.#session(bot);
    if (bot.stopped >= epoch || Date.now() >= expires || current && current.epoch !== epoch) return false;
    if (!current || bot.commandLaunch?.epoch === epoch) {
      if (!bot.commandLaunch) {
        const ready = bot.launch(room, expires).catch((error) => {
          bot.unused = undefined; // The failed launch already freed the player.
          throw error;
        }).finally(() => { bot.commandLaunch = undefined; });
        if (start) bot.unused = room;
        bot.commandLaunch = { epoch, ready };
      }
      if (bot.commandLaunch.epoch !== epoch) return false;
      await bot.commandLaunch.ready;
    }
    return true;
  }

  async checkpoint(epoch: number, key: string, request: Request): Promise<Response> {
    const reply = (status: number) => new Response(null, { status });
    const session = await MusicBot.#session(this);
    if (session?.epoch !== epoch || session.key !== key || session.phase !== "running" || session.qualification
      || this.stopped >= epoch) return reply(409);
    const refuse = (reason: "too_large" | "unreadable" | "malformed") => {
      const refusal = `${epoch}:${reason}`;
      if (this.refusedSave !== refusal) console.warn(JSON.stringify({ event: "music_save_refused", reason }));
      this.refusedSave = refusal;
      return reply(400);
    };
    const bytes = await readBody(request, RESUME_BYTES, AbortSignal.timeout(2_000));
    if (typeof bytes === "string") return refuse(bytes);
    let text: string, save: unknown, holds: number[] | null;
    try {
      text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
      save = JSON.parse(text);
      holds = JSON.parse(request.headers.get("x-music-holds") ?? "null");
    } catch { return refuse("malformed"); }
    if (holds !== null && !(Array.isArray(holds) && holds.every(Number.isSafeInteger))) return refuse("malformed");
    const guild = this.env.GUILD_MUSIC.getByName(session.guild);
    if (save === "ended") await guild.endResume(session.identity, epoch);
    else if (save === "replaced") {
      await guild.interruptResume(session.identity, epoch);
      this.ctx.waitUntil(MusicBot.#retire(this, session));
    }
    else if (save === null) await guild.saveResume(session.identity, epoch, null, holds);
    else if (typeof save === "object" && !Array.isArray(save)) await guild.saveResume(session.identity, epoch, text, holds);
    else return refuse("malformed");
    this.refusedSave = undefined;
    return reply(204);
  }

  async command(room: Session, member: string, command: PlayerCommand, expires: number): Promise<Response> {
    const { action, ...fields } = command;
    const simple = action === "status" || action === "reverse_queue" || action === "clear_queue";
    const valid = simple && !Object.keys(fields).length ? { action } : playerCommand(action, fields);
    if (!valid) return new Response(null, { status: 400 });
    return MusicBot.#playerCommand(this, room, member, valid, expires);
  }

  static async #seek(bot: MusicBot, { guild, channel, epoch, identity }: Session, forward: boolean, expires: number): Promise<PressResult> {
    const room = { guild, channel, epoch, identity };
    try {
      const clock = await readPosition(await MusicBot.#sendCommand(bot, room, { action: "status" }, expires));
      if (!clock) return NOTHING_PLAYING;
      if (clock.durationMs === null) return UNAVAILABLE;
      const target = forward ? clock.positionMs + 30_000 : Math.max(0, clock.positionMs - 10_000);
      const command: PlayerCommand = target < clock.durationMs ? { action: "seek", seconds: Math.floor(target / 1_000) } : { action: "skip" };
      const done = await MusicBot.#sendCommand(bot, room, command, expires);
      void done.body?.cancel().catch(() => {});
      return done.status === 204 ? null : done.status === 410 ? ENDED : UNAVAILABLE;
    } catch {
      return UNAVAILABLE;
    }
  }

  async lyricPosition(room: Session, expires: number): Promise<Response> {
    if (!lyricsEnabled(this.env) || expires > Date.now() + 3_000) return new Response(null, { status: 404 });
    return MusicBot.#sendCommand(this, room, { action: "status" }, expires);
  }

  static async #playerCommand(bot: MusicBot, room: Session, member: string, command: PlayerCommand | Enqueue | Join, expires: number,
    awaited?: Awaited): Promise<Response> {
    const { guild, channel, epoch, identity } = room;
    const reject = (status: number) => new Response(null, { status });
    const token = bot.env[`MUSIC_BOT_TOKEN_${identity}`];
    if (!token || ![guild, channel, member].every((id) => typeof id === "string" && SNOWFLAKE.test(id))
      || !Number.isSafeInteger(epoch) || epoch <= 0 || !Number.isSafeInteger(expires)) return reject(400);
    const container = bot.ctx.container;
    const live = (session: Stored | undefined) => session?.epoch === epoch && session.guild === guild && session.channel === channel
      && session.identity === identity && session.phase === "running" && !session.qualification && bot.stopped < epoch && container?.running;
    if (!live(await MusicBot.#session(bot))) return reject(409);
    const left = expires - Date.now();
    if (left <= 0) return reject(408);
    // These start or restart audio. Pause, skip and stop stay open so any member in the room can always quiet it.
    const starts = ["enqueue", "join", "resume", "previous"].includes(command.action);
    const away = await absent(token, guild, channel, member, left);
    if (away) return starts ? startRefusal(away) : reject(away);
    const body = command.action === "remove_mine" ? { ...command, requester: member } : command;
    if (!starts) return MusicBot.#sendCommand(bot, room, body, expires);
    const remaining = expires - Date.now();
    if (remaining <= 0) return reject(408);
    // Read after voice, so a permission lost during the voice read is caught.
    const refused = await musicRefusal(token, guild, channel, member, AbortSignal.timeout(Math.min(remaining, START_CHECK_MS)));
    if (refused) return startRefusal(refused);
    const session = await MusicBot.#session(bot);
    const rest = expires - Date.now();
    if (rest <= 0) return reject(408);
    const again = (await startRefusals(token, guild, channel, member, rest)).find(Boolean);
    if (again) return startRefusal(again);
    return MusicBot.#dispatch(bot, room, body, expires, session, awaited);
  }

  static async #sendCommand(bot: MusicBot, room: Session, command: ContainerCommand | string, expires: number): Promise<Response> {
    return MusicBot.#dispatch(bot, room, command, expires, await MusicBot.#session(bot));
  }

  /** Sends without waiting first, so a start goes out on the answers just read. */
  static async #dispatch(bot: MusicBot, room: Session, command: ContainerCommand | string, expires: number,
    session: Stored | undefined, awaited?: Awaited): Promise<Response> {
    const remaining = expires - Date.now();
    if (!Number.isSafeInteger(expires) || remaining <= 0) return new Response(null, { status: 408 });
    const container = bot.ctx.container;
    if (!session || !container?.running || session.phase !== "running" || session.qualification
      || session.epoch !== room.epoch || bot.stopped >= room.epoch || session.identity !== room.identity
      || session.guild !== room.guild || session.channel !== room.channel) return new Response(null, { status: 409 });
    const saved = typeof command === "string";
    const request = container.getTcpPort(bot.defaultPort).fetch(`http://music/${saved ? "restore" : "control"}`, {
      method: "POST", signal: AbortSignal.timeout(remaining),
      headers: { "x-music-session": session.key, "x-music-command-expires": String(expires),
        // A header, because an older player refuses a body field it does not know.
        ...(awaited && { "x-music-saved": JSON.stringify(awaited) }) },
      body: saved ? command : JSON.stringify(command),
    });
    if (!saved && command.action !== "enqueue" && command.action !== "join") return request;
    // Only these can fill a player, and it stays empty if it refused. Without a clear answer it may have taken them.
    // A full queue is no such refusal: an empty player gives it when it keeps its places for a saved queue on its way.
    let refused = false;
    try {
      const response = await request;
      refused = response.status >= 400 && response.status < 500 && response.headers.get("x-music-enqueue-result") !== "queue_full";
      return response;
    } finally {
      if (!refused) MusicBot.#needed(bot, room.epoch);
    }
  }

  static #needed(bot: MusicBot, epoch: number) {
    if (bot.unused?.epoch === epoch) bot.unused = undefined;
  }

  static async #retire(bot: MusicBot, session: Session) {
    // In-flight commands may still hold a running snapshot while destroy waits or fails.
    bot.stopped = Math.max(bot.stopped, session.epoch);
    await bot.destroy().catch(() => {});
    if (!bot.ctx.container?.running) return MusicBot.#end(bot, session);
    const current = await MusicBot.#session(bot);
    if (current?.epoch === session.epoch) await bot.ctx.storage.put(SESSION, { ...current, phase: "retiring" });
  }

  static async #end(bot: MusicBot, session: Session) {
    if (bot.unused?.epoch === session.epoch) bot.unused = undefined;
    if ((await MusicBot.#session(bot))?.epoch === session.epoch) await bot.ctx.storage.delete(SESSION);
    await bot.env.GUILD_MUSIC.getByName(session.guild).release(session.identity, session.epoch);
  }

  async heartbeat(epoch: number, key: string, card = false): Promise<boolean | CardLook> {
    const session = await MusicBot.#session(this);
    if (session?.epoch !== epoch || session.key !== key) return false;
    if (session.phase === "starting") return false;
    const guild = this.env.GUILD_MUSIC.getByName(session.guild);
    if (session.phase === "running" && await guild.renew(session.identity, epoch)) {
      if ((await MusicBot.#session(this))?.key === key) this.renewActivityTimeout();
      return card && session.cardMarker ? await cardLook(guild) ?? true : true;
    }
    if ((await MusicBot.#session(this))?.key === key) await this.destroy();
    return false;
  }

  async occupancy(epoch: number, key: string): Promise<Response> {
    const live = async () => {
      const session = await MusicBot.#session(this);
      return session?.epoch === epoch && session.key === key && session.phase === "running"
        && !session.qualification && this.stopped < epoch && this.ctx.container?.running ? session : undefined;
    };
    const session = await live();
    if (!session) return new Response(null, { status: 409 });
    const guild = this.env.GUILD_MUSIC.getByName(session.guild);
    const [settings, state] = await Promise.all([guild.settings(), humansPresent(this.env, session.guild, session.channel)]);
    if (!await live()) return new Response(null, { status: 409 });
    return privateJson({ stay_247: settings.stay_247, pause_when_empty: settings.pause_when_empty, presence: state });
  }

  async reportPlayback(epoch: number, key: string, request: Request): Promise<Response> {
    const current = async () => {
      const session = await MusicBot.#session(this);
      if (session?.epoch === epoch && session.key === key && session.phase === "running" && !session.qualification
        && this.stopped < epoch && this.ctx.container?.running) return session;
    };
    if (!await current()) return new Response(null, { status: 409 });
    if (!hasListenBrainzToken(this.env) && this.env.MUSIC_HISTORY !== "1") return new Response(null, { status: 204 });
    const report = await playbackReport(request);
    if (!report) return new Response(null, { status: 400 });
    const session = await current();
    if (!session) return new Response(null, { status: 409 });
    try {
      await this.env.GUILD_MUSIC.getByName(session.guild).reportPlayback(session.identity, epoch, report);
      return new Response(null, { status: 204 });
    } catch {
      return new Response(null, { status: 502 });
    }
  }

  async publishCard(epoch: number, key: string, request: Request): Promise<Response> {
    const current = async () => {
      const session = await MusicBot.#session(this);
      if (session?.epoch === epoch && session.key === key && session.phase === "running" && session.cardMarker
        && this.stopped < epoch && this.ctx.container?.running) return session;
    };
    if (!await current()) return new Response(null, { status: 409 });
    const update = await cardUpdate(request);
    if (!update) return new Response(null, { status: 400 });
    const session = await current();
    if (session?.cardMarker !== update.marker) return new Response(null, { status: 409 });
    try {
      const { status, after } = await this.env.GUILD_MUSIC.getByName(session.guild).publishCard(session.identity, epoch, update);
      return new Response(null, { status, headers: after ? { "retry-after": after } : {} });
    } catch {
      return new Response(null, { status: 502 });
    }
  }

  async press(epoch: number, press: Press, expires: number, history?: HistorySong[]): Promise<PressResult> {
    const session = await MusicBot.#session(this);
    const container = this.ctx.container;
    const button = control(press.customId);
    const deadline = Math.min(expires, Date.now() + 10_000);
    const remaining = deadline - Date.now();
    if (session?.epoch !== epoch || session.phase !== "running" || session.qualification || this.stopped >= epoch
      || !container?.running || remaining <= 0) return ENDED;
    if (!button || button.marker !== session.cardMarker) return STALE;
    if (button.action === "seek_back" || button.action === "seek_forward") return MusicBot.#seek(this, session, button.action === "seek_forward", deadline);
    if (button.action === "play" || button.action === "previous") {
      // The server checked both before calling here; check again after that wait, just before the player starts audio.
      const token = this.env[`MUSIC_BOT_TOKEN_${session.identity}`];
      const [away, refused] = token ? await startRefusals(token, session.guild, session.channel, press.user, remaining) : [503, undefined] as const;
      if (away === 403) return notListening(session.channel);
      if (refused === 403) return notPermitted(session.channel);
      if (away || refused) return UNAVAILABLE;
      if (this.stopped >= epoch || !container.running || deadline <= Date.now()) return ENDED;
    }
    const signal = AbortSignal.timeout(deadline - Date.now());
    try {
      // Straight to the running process's port: containerFetch would start a stopped container.
      const response = await container.getTcpPort(this.defaultPort).fetch("http://music/control", {
        method: "POST", signal,
        headers: { "content-type": "application/json", "x-music-session": session.key, "x-music-command-expires": String(deadline) },
        body: JSON.stringify({ action: "card", revision: button.revision, button: button.action, ...(history && { history }) }),
      });
      void response.body?.cancel().catch(() => {});
      if (response.status === 412) return STALE;
      if (response.status === 410) return ENDED;
      if (response.status === 409 && button.action === "previous") return "The previous track is unavailable.";
      if (response.status === 409 && button.action === "queue_prev") return NEEDS_HISTORY;
      return response.status === 204 ? null : UNAVAILABLE;
    } catch {
      return UNAVAILABLE;
    }
  }

  async confirmAutoplay(epoch: number, key: string, request: Request): Promise<Response> {
    const refused = () => new Response(null, { status: 409 });
    const session = await MusicBot.#session(this);
    if (session?.epoch !== epoch || session.key !== key || session.phase !== "running" || session.qualification
      || this.stopped >= epoch || !this.ctx.container?.running) return refused();
    const guild = this.env.GUILD_MUSIC.getByName(session.guild);
    const revision = () => guild.autoplayRevision(session.identity, epoch);
    const path = new URL(request.url).pathname;
    if (path === "/autoplay/revision") return privateJson(await revision());
    const token = this.env[`MUSIC_BOT_TOKEN_${session.identity}`];
    const callback = this.env.TWO_BOT;
    const input = token && callback ? { room: session, token, callback, secret: this.env.MUSIC_CONTROL_HMAC ?? "" } : undefined;
    const similarEnabled = this.env.MUSIC_SIMILAR_AUTOPLAY === "1";
    try {
      if (path === "/autoplay/similar" && similarEnabled) return await MusicBot.#commitSimilar(this, session, request);
      if (path === "/autoplay/candidates") {
        // The player asks once, as soon as it is up or took the Join, so the answer waits for the switch.
        if (this.autoplayStart?.epoch === epoch) await this.autoplayStart.done;
        const enabled = await revision();
        if (enabled !== null) {
          return input ? await autoplayCandidates(input, enabled, async () => this.stopped < epoch && await revision() === enabled) : refused();
        }
        const seed = request.headers.get("x-music-seed");
        if (!similarEnabled || !seed) return refused();
        const similarRevision = () => guild.autoplayRevision(session.identity, epoch, "similar");
        const switch_revision = await similarRevision();
        if (switch_revision === null) return refused();
        const similar = await this.env.CATALOGUE.getByName("nntune").similar(seed);
        return similar && this.stopped < epoch && await similarRevision() === switch_revision
          ? privateJson({ switch_revision, similar }) : refused();
      }
      if (path !== "/autoplay" || !input) return refused();
      const body = await boundedBody(request, 512, AbortSignal.timeout(AUTOPLAY_TURN_MS));
      const { confirmation, switch_revision } = JSON.parse(new TextDecoder().decode(body));
      if (confirmation.guild_id !== session.guild || typeof confirmation.user_id !== "string"
        || !SNOWFLAKE.test(confirmation.user_id)) return refused();
      const expires = await guild.admitAutoplay(session.guild, session.identity, epoch, switch_revision, confirmation.attempt_id);
      const left = (expires ?? 0) - Date.now();
      if (left <= 0) return refused();
      const signal = AbortSignal.timeout(left);
      const settle = () => guild.settleAutoplay(session.identity, epoch, confirmation.attempt_id);
      const decline = async () => {
        await settle();
        return new Response(null, { status: 422 });
      };
      const voice = await eligibleVoice(input, confirmation.user_id, signal);
      if (signal.aborted || !voice || voice === "rate_limited") return refused();
      if (voice === "ineligible") return await decline();
      const result = await readback(input, "confirm", confirmation, signal, confirmation.attempt_id);
      if (result.status === 409) return await decline();
      if (!result.ok || signal.aborted) return refused();
      const { attempt_id, show_name } = await result.json<{ attempt_id: unknown; show_name: unknown }>();
      if (attempt_id !== confirmation.attempt_id || typeof show_name !== "boolean") return refused();
      const member = voice.member;
      const display_name = show_name ? [member?.nick, member?.user?.global_name, member?.user?.username]
        .find((name) => typeof name === "string" && name.trim() && name.length <= 128) : undefined;
      this.ctx.waitUntil(settle());
      return privateJson({ attempt_id, show_name, display_name });
    } catch { }
    return refused();
  }

  static async #commitSimilar(bot: MusicBot, session: Stored, request: Request): Promise<Response> {
    const { guild, identity, epoch } = session;
    const refused = () => new Response(null, { status: 409 });
    const body = await boundedBody(request, 512, AbortSignal.timeout(AUTOPLAY_TURN_MS));
    if (!body) return refused();
    const { switch_revision, queue_revision, recording_mbid, duration_ms } = JSON.parse(new TextDecoder().decode(body));
    if (!Number.isSafeInteger(queue_revision) || queue_revision < 0 || !Number.isSafeInteger(duration_ms)
      || typeof recording_mbid !== "string") return refused();
    const owner = bot.env.GUILD_MUSIC.getByName(guild);
    const attempt = crypto.randomUUID().replaceAll("-", "");
    const expires = await owner.admitAutoplay(guild, identity, epoch, switch_revision, attempt, "similar");
    const live = await MusicBot.#session(bot);
    const container = bot.ctx.container;
    const remaining = (expires ?? 0) - Date.now();
    if (remaining <= 0 || live?.epoch !== epoch || live.key !== session.key || live.phase !== "running"
      || bot.stopped >= epoch || !container?.running) return refused();
    const response = await container.getTcpPort(bot.defaultPort).fetch("http://music/control", {
      method: "POST", signal: AbortSignal.timeout(remaining),
      headers: { "x-music-session": session.key, "x-music-command-expires": String(expires) },
      body: JSON.stringify({ action: "commit_similar", queue_revision, recording_mbid, duration_ms }),
    });
    await response.body?.cancel();
    if (response.status !== 204) return refused();
    await owner.settleAutoplay(identity, epoch, attempt);
    return new Response(null, { status: 204 });
  }

  async refreshSettings(epoch: number): Promise<void> {
    const session = await MusicBot.#session(this);
    const container = this.ctx.container;
    if (session?.epoch !== epoch || session.phase !== "running" || this.stopped >= epoch || !container?.running) return;
    const response = await container.getTcpPort(this.defaultPort).fetch("http://music/control", {
      method: "POST", signal: AbortSignal.timeout(1_500), headers: { "x-music-session": session.key }, body: `{"action":"settings"}`,
    });
    response.body?.cancel().catch(() => {});
  }

  async reserveAutoplay(epoch: number, body: string, expires: number): Promise<boolean> {
    const session = await MusicBot.#session(this);
    const container = this.ctx.container;
    const left = expires - Date.now();
    if (session?.epoch !== epoch || session.phase !== "running" || this.stopped >= epoch || !container?.running || left <= 0) return false;
    const response = await container.getTcpPort(this.defaultPort).fetch("http://music/control", {
      method: "POST", signal: AbortSignal.timeout(left), headers: { "x-music-session": session.key },
      body: `{"action":"reserve_autoplay","confirmation":${body}}`,
    });
    response.body?.cancel().catch(() => {});
    return response.status === 204 && Date.now() < expires;
  }

  async receipt(epoch: number): Promise<{ status: number; body: string } | null> {
    const session = await MusicBot.#session(this);
    const container = this.ctx.container;
    if (session?.epoch !== epoch || session.phase !== "running" || this.stopped >= epoch || !container?.running) return null;
    // This wait is no proxied request and the qualification player sends no heartbeats,
    // so without renewals the SDK stops the container `sleepAfter` into a long soak.
    const alive = setInterval(() => this.renewActivityTimeout(), 60_000);
    try {
      const response = await container.getTcpPort(this.defaultPort).fetch("http://music/receipt", { signal: AbortSignal.timeout(RECEIPT_MS + soakSeconds(this.env) * 1000) });
      const body = response.headers.get("x-music-epoch") === String(epoch)
        ? await boundedBody(response, 2048) : (await response.body?.cancel(), undefined);
      return body ? { status: response.status, body: new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(body) } : null;
    } catch {
      return null;
    } finally {
      clearInterval(alive);
    }
  }

  async stopAndConfirm(epoch: number): Promise<boolean> {
    this.stopped = Math.max(this.stopped, epoch);
    const session = await MusicBot.#session(this);
    if (session && session.epoch > epoch) return false;
    await this.ctx.storage.put(FENCE, Math.max(epoch, await this.ctx.storage.get<number>(FENCE) ?? 0));
    await this.launching;
    if (this.ctx.container?.running) await this.destroy();
    if (this.ctx.container?.running) return false;
    if ((await MusicBot.#session(this))?.epoch === session?.epoch) await this.ctx.storage.delete(SESSION);
    return true;
  }

  /** This SDK hook is also an RPC method, so only an exit the runtime confirms ends the lease. */
  override async onStop(exit?: { exitCode: number }) {
    if (this.ctx.container?.running) return;
    const session = await MusicBot.#session(this);
    if (session?.phase !== "running") return;
    if (exit?.exitCode && this.stopped < session.epoch) {
      await this.env.GUILD_MUSIC.getByName(session.guild).interruptResume(session.identity, session.epoch).catch(() => {});
    }
    await MusicBot.#end(this, session);
  }
}
