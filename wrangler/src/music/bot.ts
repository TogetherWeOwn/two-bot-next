import { Container } from "@cloudflare/containers";
import { MUSIC_HOST } from "../music-bridge.ts";
import { type MusicEnv, SNOWFLAKE } from "./guild.ts";

const SESSION = "session";
// The highest epoch ever launched or stopped here; older launches are refused.
const FENCE = "fence";

type Session = { guild: string; channel: string; identity: number; epoch: number; phase?: "starting" | "running" };

/** The container's 30 s heartbeat, attributed by the platform-supplied container ID. */
async function heartbeat(request: Request, env: MusicEnv, ctx: { containerId: string }): Promise<Response> {
  const raw = request.headers.get("x-music-epoch") ?? "";
  if (request.method !== "POST" || new URL(request.url).pathname !== "/heartbeat" || !/^[1-9]\d{0,15}$/.test(raw)) {
    return new Response(null, { status: 400 });
  }
  const bot = env.MUSIC_BOT.get(env.MUSIC_BOT.idFromString(ctx.containerId));
  return new Response(null, { status: await bot.heartbeat(Number(raw)) ? 204 : 409 });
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

  static {
    // Calls to two-bot arrive with its Rust receiver (Phase 9a.2), epoch-checked here.
    this.outboundByHost = { [MUSIC_HOST]: heartbeat };
  }

  private session() {
    return this.ctx.storage.get<Session>(SESSION);
  }

  /** Starts the container for a newly granted lease, passing only that identity's token. */
  async launch(session: Session): Promise<void> {
    const token = this.env[`MUSIC_BOT_TOKEN_${session.identity}`];
    if (!token || !SNOWFLAKE.test(session.guild) || !SNOWFLAKE.test(session.channel)) throw RangeError("invalid session");
    if ((await this.ctx.storage.get<number>(FENCE) ?? 0) >= session.epoch) throw RangeError("stale epoch");
    if (this.ctx.container?.running) throw Error("previous container still running");
    // A late exit event from the previous process ignores a "starting" session.
    await this.ctx.storage.put({ [FENCE]: session.epoch, [SESSION]: { ...session, phase: "starting" } });
    try {
      await this.startAndWaitForPorts({ startOptions: { envVars: {
        MUSIC_DISCORD_TOKEN: token, MUSIC_GUILD_ID: session.guild, MUSIC_CHANNEL_ID: session.channel,
        MUSIC_EPOCH: String(session.epoch), NNTUNE_API_BASE: this.env.NNTUNE_API_BASE ?? "", NNTUNE_API_KEY: this.env.NNTUNE_API_KEY ?? "",
      } } });
    } catch (error) {
      await this.end(session);
      throw error;
    }
    await this.ctx.storage.put(SESSION, { ...session, phase: "running" });
  }

  private async end(session: Session) {
    await this.ctx.storage.delete(SESSION);
    await this.env.GUILD_MUSIC.getByName(session.guild).release(session.identity, session.epoch);
  }

  /** Renews the guild lease and the inactivity timer, or stops a container whose lease is gone. */
  async heartbeat(epoch: number): Promise<boolean> {
    const session = await this.session();
    // A queued beat from an earlier, already-stopped process never touches the current one.
    if (session?.epoch !== epoch) return false;
    if (!await this.env.GUILD_MUSIC.getByName(session.guild).renew(session.identity, epoch)) {
      await this.destroy();
      return false;
    }
    this.renewActivityTimeout();
    return true;
  }

  /** Stops this identity's container and reports whether its exit is confirmed. */
  async stopAndConfirm(epoch: number): Promise<boolean> {
    const session = await this.session();
    if (session && session.epoch > epoch) return false;
    await this.ctx.storage.put(FENCE, Math.max(epoch, await this.ctx.storage.get<number>(FENCE) ?? 0));
    if (this.ctx.container?.running) await this.destroy();
    if (this.ctx.container?.running) return false;
    await this.ctx.storage.delete(SESSION);
    return true;
  }

  /** Crash, inactivity stop or destroy of the running process: end its lease once. */
  override async onStop() {
    const session = await this.session();
    if (session?.phase === "running") await this.end(session);
  }
}
