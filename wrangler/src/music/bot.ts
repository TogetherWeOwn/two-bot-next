import { Container } from "@cloudflare/containers";
import { MUSIC_HOST } from "../music-bridge.ts";
import { AUTOPLAY_TURN_MS, ENDED, type MusicEnv, type MusicSettings, SNOWFLAKE, STALE, UNAVAILABLE } from "./guild.ts";
import { control, NEEDS_HISTORY, type Press, type PressResult } from "./interactions.ts";
import { boundedBody, playerCommand, type PlayerCommand } from "./control.ts";
import { lyricsEnabled, readPosition } from "./lyrics.ts";
import { autoplayCandidates, eligibleVoice, humansPresent, musicCommandId, privateJson, readback } from "./autoplay.ts";
import { type LiveHint, nntuneContainerEnv, nntunePlaybackSession } from "./nntune.ts";
import { cardEnv, cardUpdate } from "./card.ts";
import type { HistorySong } from "./history.ts";
import { playbackReport } from "./listen.ts";
import { hasListenBrainzToken } from "./scrobbler.ts";

const SESSION = "session";
const NOTHING_PLAYING = "Nothing is playing.";
// The highest epoch ever launched or stopped here; older launches are refused.
const FENCE = "fence";
// Leave time for stop and release within the staging request's 180 s limit.
const QUALIFICATION_START_MS = 45_000;
const RECEIPT_MS = 125_000;
/** The qualification soak in seconds, 1 to 900; 0 plays the fixture once. */
const soakSeconds = (env: MusicEnv) => {
  const seconds = Number(env.MUSIC_SOAK_SECONDS);
  return Number.isInteger(seconds) && seconds > 0 && seconds <= 900 ? seconds : 0;
};
// music-worker session.rs MAX_RESUME_BYTES: a save must fit back into its replacement.
const RESUME_BYTES = 256 * 1024;
// A retried cold start needs this long before the enqueue deadline: a realistic start, plus the
// voice-state read and control request that still follow it. The retry is aborted that much early.
const START_RETRY_RESERVE_MS = 3_000;
const START_RETRY_MIN_MS = 10_000;

type Session = { guild: string; channel: string; identity: number; epoch: number; qualification?: true | "saturation" };
/** The server's card settings, as music-worker reads them from its env and heartbeat headers. */
type CardLook = { accent: "cover" | "off"; art: "small" | "large" };
const DEFAULT_LOOK: CardLook = { accent: "cover", art: "small" };
const cardLook = (guild: { settings(): Promise<MusicSettings> }): Promise<CardLook | undefined> => guild.settings()
  .then(({ accent, small_art }) => ({ accent, art: small_art ? "small" as const : "large" as const }), () => undefined);
type Stored = Session & { key: string; phase: "starting" | "running" | "retiring" };
type Enqueue = { action: "enqueue"; recording_mbid: string; duration_ms: number; requester: string; play_next?: true; requested_at_ms?: number;
  live?: LiveHint };
type RemoveMine = Extract<PlayerCommand, { action: "remove_mine" }>;
type Join = { action: "join" };
type ContainerCommand = Enqueue | Join | Exclude<PlayerCommand, RemoveMine> | (RemoveMine & { requester: string });

/** Private container traffic, bound to its DO by the platform and to its launch by key and epoch. */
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

/**
 * One per guild and identity. Runs that identity's music-worker container for
 * exactly one lease epoch. Without heartbeats the SDK's inactivity timeout
 * stops the container, and the lease ends once its exit is observed.
 */
export class MusicBot extends Container<MusicEnv> {
  override defaultPort = 8080;
  // The owner's idle timeout X (plan §4.1). Heartbeats renew it.
  override sleepAfter = "5m";
  // Voice UDP needs internet; the worker's HTTP client enforces its own allowlist.
  override enableInternet = true;
  override interceptHttps = true;
  // In-memory ordering between a launch in flight and a stop of its epoch.
  private launching: Promise<unknown> | undefined;
  private admitting = false;
  private commandLaunch: { epoch: number; ready: Promise<void> } | undefined;
  private stopped = 0;

  static {
    // Calls to two-bot arrive with its Rust receiver (Phase 9a.2), epoch-checked here.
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

  // Helpers are static #private: off the RPC surface, and usable on instances
  // the tests build without the SDK constructor.
  static #session(bot: MusicBot) {
    return bot.ctx.storage.get<Stored & { cardMarker?: string }>(SESSION);
  }

  /** Starts the container for a newly granted lease, passing only that identity's token. */
  async launch(session: Session, deadline?: number): Promise<void> {
    if (this.admitting) throw Error("launch already in progress");
    this.admitting = true;
    try { await MusicBot.#launch(this, session, deadline); }
    finally { this.admitting = false; }
  }

  /** `deadline` (epoch ms) lets a member's command retry one failed cold start while it can still be answered. */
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
    // A runtime that restarts a retired instance by itself must not hold up its replacement.
    if (!bot.launching && bot.ctx.container?.running && !await MusicBot.#session(bot)) await bot.destroy();
    if (bot.launching || bot.ctx.container?.running) throw Error("previous container still running");
    const key = [...crypto.getRandomValues(new Uint8Array(16))].map((byte) => byte.toString(16).padStart(2, "0")).join("");
    const launch = { ...session, key, ...(card ? { cardMarker: card.MUSIC_CARD_MARKER } : {}) };
    // A late exit event from the previous process ignores a "starting" session.
    await bot.ctx.storage.put({ [FENCE]: session.epoch, [SESSION]: { ...launch, phase: "starting" } });
    if (bot.stopped >= session.epoch) {
      await MusicBot.#retire(bot, session);
      throw Error("stopped during launch");
    }
    const start = (cancellationOptions?: object) => bot.startAndWaitForPorts({
      // Serial qualification joins repeatedly destroy and reallocate the same container.
      // Give the SDK time to recover transient allocation failures within this epoch.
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
    // One run covers both attempts, so a stop of this epoch waits for the retry and then wins.
    const run = (async () => {
      try {
        await start();
      } catch (error) {
        const left = () => deadline === undefined || !Number.isSafeInteger(deadline) || session.qualification ? 0 : deadline - Date.now();
        // Retry once with a clean container, only while this epoch, the stop marker and the deadline allow it.
        if (left() < START_RETRY_MIN_MS || bot.stopped >= session.epoch
          || (await bot.ctx.storage.get<number>(FENCE) ?? 0) !== session.epoch) throw error;
        await bot.destroy().catch(() => {});
        // The destroy takes time too: recheck everything before a credentialed process is started again.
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
    // A stop of this epoch during startup wins: the process never serves it.
    if (bot.stopped >= session.epoch) {
      await MusicBot.#retire(bot, session);
      throw Error("stopped during launch");
    }
    await bot.ctx.storage.put(SESSION, { ...launch, phase: "running" });
  }

  /** Queue one recording for a live guild lease, sharing a cold start for that epoch. */
  async enqueue(room: Session, member: string, recording: string, duration: number, expires: number, playNext = false,
    requested_at_ms?: number, live?: LiveHint): Promise<number | "already_queued"> {
    const { guild, channel, epoch, identity } = room;
    const token = this.env[`MUSIC_BOT_TOKEN_${identity}`];
    if (!token || ![guild, channel, member].every((id) => typeof id === "string" && SNOWFLAKE.test(id))
      || !Number.isSafeInteger(epoch) || epoch <= 0 || !Number.isSafeInteger(expires)) return 400;
    if (!await MusicBot.#awake(this, room, expires)) return 409;
    const response = await MusicBot.#playerCommand(this, room, member,
      { action: "enqueue", recording_mbid: recording, duration_ms: duration, requester: member,
        ...(requested_at_ms === undefined ? {} : { requested_at_ms }),
        ...(live && { live }),
        ...(playNext && { play_next: true }) }, expires);
    void response.body?.cancel().catch(() => {});
    if (response.status === 200 && response.headers.get("x-music-enqueue-result") === "already_queued") return "already_queued";
    return [204, 403, 408, 409].includes(response.status) ? response.status : 503;
  }

  /** Connect this lease's player to voice with nothing queued. */
  async join(room: Session, member: string, expires: number): Promise<number> {
    if (!await MusicBot.#awake(this, room, expires)) return 409;
    const response = await MusicBot.#playerCommand(this, room, member, { action: "join" }, expires);
    void response.body?.cancel().catch(() => {});
    return response.status;
  }

  /** Hands a replaced player's saved session to this lease's container, starting it if needed. */
  async restore(room: Session, state: string, expires: number): Promise<number> {
    if (!await MusicBot.#awake(this, room, expires)) return 409;
    // Forwarded as text, exactly as the old player wrote it.
    const response = await MusicBot.#sendCommand(this, room, state, expires);
    void response.body?.cancel().catch(() => {});
    return response.status;
  }

  /** Starts the lease's container once, shared by concurrent callers. False when the epoch is over. */
  static async #awake(bot: MusicBot, room: Session, expires: number): Promise<boolean> {
    const { epoch } = room;
    const current = await MusicBot.#session(bot);
    if (bot.stopped >= epoch || Date.now() >= expires || current && current.epoch !== epoch) return false;
    if (!current || bot.commandLaunch?.epoch === epoch) {
      if (!bot.commandLaunch) {
        const ready = bot.launch(room, expires).finally(() => { bot.commandLaunch = undefined; });
        bot.commandLaunch = { epoch, ready };
      }
      if (bot.commandLaunch.epoch !== epoch) return false;
      await bot.commandLaunch.ready;
    }
    return true;
  }

  /**
   * The player's save for a replacement: its queue, `null` for nothing to bring back,
   * "ended" for a session that is over, or "replaced" once it has left voice for good.
   */
  async checkpoint(epoch: number, key: string, request: Request): Promise<Response> {
    const reply = (status: number) => new Response(null, { status });
    const session = await MusicBot.#session(this);
    if (session?.epoch !== epoch || session.key !== key || session.phase !== "running" || session.qualification
      || this.stopped >= epoch) return reply(409);
    const bytes = await boundedBody(request, RESUME_BYTES, AbortSignal.timeout(2_000));
    if (!bytes) return reply(400);
    let text: string, save: unknown;
    try {
      text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
      save = JSON.parse(text);
    } catch { return reply(400); }
    const guild = this.env.GUILD_MUSIC.getByName(session.guild);
    if (save === "ended") await guild.endResume(session.identity, epoch);
    // Retiring here, not on the exit, also covers a platform that restarts the instance by itself.
    else if (save === "replaced") {
      await guild.interruptResume(session.identity, epoch);
      this.ctx.waitUntil(MusicBot.#retire(this, session));
    }
    else if (save === null) await guild.saveResume(session.identity, epoch, null);
    else if (typeof save === "object" && !Array.isArray(save)) await guild.saveResume(session.identity, epoch, text);
    else return reply(400);
    return reply(204);
  }

  /** Control a running lease without starting a stopped container. */
  async command(room: Session, member: string, command: PlayerCommand, expires: number): Promise<Response> {
    const { action, ...fields } = command;
    const simple = action === "status" || action === "reverse_queue" || action === "clear_queue";
    const valid = simple && !Object.keys(fields).length ? { action } : playerCommand(action, fields);
    if (!valid) return new Response(null, { status: 400 });
    return MusicBot.#playerCommand(this, room, member, valid, expires);
  }

  /**
   * The Seek Controls panel is its own message and outlives card revisions, so its buttons cannot name one. They read the
   * clock and send the seek control a card press would (music-worker session.rs card_command: 10 s back, 30 s forward, past the end skips).
   */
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

  /** Read the clock of the same running lease after a lyrics view was admitted. */
  async lyricPosition(room: Session, expires: number): Promise<Response> {
    if (!lyricsEnabled(this.env) || expires > Date.now() + 3_000) return new Response(null, { status: 404 });
    return MusicBot.#sendCommand(this, room, { action: "status" }, expires);
  }

  static async #playerCommand(bot: MusicBot, room: Session, member: string, command: PlayerCommand | Enqueue | Join, expires: number): Promise<Response> {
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
    const read = AbortSignal.timeout(Math.min(left, 3_000));
    const voice = await fetch(`https://discord.com/api/v10/guilds/${guild}/voice-states/${member}`, {
      headers: { authorization: `Bot ${token}` }, redirect: "manual", signal: read,
    });
    const data = voice.ok ? await boundedBody(voice, 4096, read) : undefined;
    if (!voice.ok) void voice.body?.cancel().catch(() => {});
    if (!data || read.aborted) return reject(voice.status === 404 ? 403 : 503);
    const state = JSON.parse(new TextDecoder().decode(data));
    if (state?.user_id !== member || state.channel_id !== channel) return reject(403);
    const body = command.action === "remove_mine" ? { ...command, requester: member } : command;
    return MusicBot.#sendCommand(bot, room, body, expires);
  }

  /** A string is a saved session for the player's restore route; anything else is a control command. */
  static async #sendCommand(bot: MusicBot, room: Session, command: ContainerCommand | string, expires: number): Promise<Response> {
    const session = await MusicBot.#session(bot);
    const remaining = expires - Date.now();
    if (!Number.isSafeInteger(expires) || remaining <= 0) return new Response(null, { status: 408 });
    const container = bot.ctx.container;
    if (!session || !container?.running || session.phase !== "running" || session.qualification
      || session.epoch !== room.epoch || bot.stopped >= room.epoch || session.identity !== room.identity
      || session.guild !== room.guild || session.channel !== room.channel) return new Response(null, { status: 409 });
    const saved = typeof command === "string";
    return container.getTcpPort(bot.defaultPort).fetch(`http://music/${saved ? "restore" : "control"}`, {
      method: "POST", signal: AbortSignal.timeout(remaining),
      headers: { "x-music-session": session.key, "x-music-command-expires": String(expires) },
      body: saved ? command : JSON.stringify(command),
    });
  }

  /**
   * Destroys the process; only a confirmed exit ends the lease. A survivor is
   * marked retiring: its heartbeats stop it again and never renew, so the
   * lease expires and is reaped.
   */
  static async #retire(bot: MusicBot, session: Session) {
    await bot.destroy().catch(() => {});
    if (!bot.ctx.container?.running) return MusicBot.#end(bot, session);
    const current = await MusicBot.#session(bot);
    if (current?.epoch === session.epoch) await bot.ctx.storage.put(SESSION, { ...current, phase: "retiring" });
  }

  static async #end(bot: MusicBot, session: Session) {
    if ((await MusicBot.#session(bot))?.epoch === session.epoch) await bot.ctx.storage.delete(SESSION);
    await bot.env.GUILD_MUSIC.getByName(session.guild).release(session.identity, session.epoch);
  }

  /** Renews the guild lease and the inactivity timer, or stops a container whose lease is gone. */
  async heartbeat(epoch: number, key: string, card = false): Promise<boolean | CardLook> {
    const session = await MusicBot.#session(this);
    // A beat from an earlier process, or a forged key, never touches the current one.
    if (session?.epoch !== epoch || session.key !== key) return false;
    // Only a launch that finished starting renews; one still starting waits for that.
    if (session.phase === "starting") return false;
    const guild = this.env.GUILD_MUSIC.getByName(session.guild);
    if (session.phase === "running" && await guild.renew(session.identity, epoch)) {
      // A replacement may have launched during the await; its timer is its own.
      if ((await MusicBot.#session(this))?.key === key) this.renewActivityTimeout();
      return card && session.cardMarker ? await cardLook(guild) ?? true : true;
    }
    // Only if this launch is still the current one after the await.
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

  /** Hands a voice-checked press to this epoch's running process. */
  async press(epoch: number, press: Press, expires: number, history?: HistorySong[]): Promise<PressResult> {
    const session = await MusicBot.#session(this);
    const container = this.ctx.container;
    // A lease that lapsed during the hand-off may not have been reaped yet.
    const button = control(press.customId);
    const deadline = Math.min(expires, Date.now() + 10_000);
    const remaining = deadline - Date.now();
    if (session?.epoch !== epoch || session.phase !== "running" || session.qualification || this.stopped >= epoch
      || !container?.running || remaining <= 0) return ENDED;
    if (!button || button.marker !== session.cardMarker) return STALE;
    const signal = AbortSignal.timeout(remaining);
    if (button.action === "seek_back" || button.action === "seek_forward") return MusicBot.#seek(this, session, button.action === "seek_forward", deadline);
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

  /** The container supplies a selected candidate bound to its launch. */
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
      if (result.status === 409) return await decline(); // two-bot reports a stale favorite version
      if (!result.ok || signal.aborted) return refused();
      const { attempt_id, show_name } = await result.json<{ attempt_id: unknown; show_name: unknown }>();
      if (attempt_id !== confirmation.attempt_id || typeof show_name !== "boolean") return refused();
      const member = voice.member;
      const display_name = show_name ? [member?.nick, member?.user?.global_name, member?.user?.username]
        .find((name) => typeof name === "string" && name.trim() && name.length <= 128) : undefined;
      this.ctx.waitUntil(settle());
      return privateJson({ attempt_id, show_name, display_name });
    } catch { /* a failed voice check or ambiguous confirmation refuses the pick */ }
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
    // Keep the guild turn through the actor's queue commit, or through its deadline on an uncertain reply.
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

  /** Asks this epoch's player to read the server's settings now instead of at its next heartbeat and room check. */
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

  /**
   * The staging qualification's playback receipt from this epoch's running process,
   * or null when that process is gone or answers for another epoch. It waits for the
   * whole join, playback and leave.
   */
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
      // Fatal and BOM-preserving: malformed or prefixed text reaches the gate as sent, never repaired.
      return body ? { status: response.status, body: new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(body) } : null;
    } catch {
      return null;
    } finally {
      clearInterval(alive);
    }
  }

  /** Stops this identity's container and reports whether its exit is confirmed. */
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

  /**
   * Crash, inactivity stop or destroy of the running process: end its lease once.
   * This SDK hook is also an RPC method, so only an exit the runtime confirms ends the lease.
   */
  override async onStop(exit?: { exitCode: number }) {
    if (this.ctx.container?.running) return;
    const session = await MusicBot.#session(this);
    if (session?.phase !== "running") return;
    // A crash or kill the Worker did not ask for leaves a queue worth bringing back; a clean exit does not.
    if (exit?.exitCode && this.stopped < session.epoch) {
      await this.env.GUILD_MUSIC.getByName(session.guild).interruptResume(session.identity, session.epoch).catch(() => {});
    }
    await MusicBot.#end(this, session);
  }
}
