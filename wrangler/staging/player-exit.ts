// Staging-only entry that reads whether one stored player's container still runs (docs/staging-music-player-exit.md).
// It serves the music source with MusicBot replaced, because waking the real one is not a read: its constructor arms an
// alarm, and that alarm can end the session, release the lease and reach Discord. This MusicBot is not a Container: it has
// no code that starts, stops or calls one, and it writes nothing. Only a service binding reaches PlayerExit.
import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";
import { SNOWFLAKE } from "../src/music/guild.ts";
import { SLOTS } from "./player-exit-check.ts";

export { Catalogue, ContainerProxy, GuildMusic, MusicControl } from "../src/music/index.ts";

type ReaderEnv = {
  MUSIC_BOT: DurableObjectNamespace<MusicBot>;
  MUSIC_GUILD_ID?: string;
  MUSIC_POOL_SIZE?: string;
  CF_VERSION_METADATA?: WorkerVersionMetadata;
};
/** `running` is the runtime's own answer, null without one. The rest is what the real MusicBot and the SDK stored. */
export type PlayerState = {
  player: string; version: string | null; running: boolean | null;
  fence: number | null; session: boolean; sdk: string | null; alarm: number | null;
};
/** `slot` is null, and no object was woken, when the player is none of the guild's slots. */
export type Reading = { nonce: string; version: string | null; pool: string | null; slot: number | null; state: PlayerState | null };

export class MusicBot extends DurableObject<ReaderEnv> {
  async state(): Promise<PlayerState> {
    const { id, storage, container } = this.ctx;
    const stored = await storage.get<any>(["fence", "session", "__CF_CONTAINER_STATE"]);
    return {
      player: id.toString(), version: this.env.CF_VERSION_METADATA?.id ?? null, running: container?.running ?? null,
      fence: stored.get("fence") ?? null, session: stored.has("session"), sdk: stored.get("__CF_CONTAINER_STATE")?.status ?? null,
      alarm: await storage.getAlarm(),
    };
  }

  /**
   * An alarm the real MusicBot left is not this entry's to run, and arming it again would be a write, so every attempt fails.
   * The runtime deletes an alarm after its seventh failure, and failures under the real MusicBot count too. Nothing brings it
   * back, and `state` then reads as if there had been none. That is why music-player-exit.py refuses to serve this entry.
   */
  override alarm(): never {
    throw Error("the player exit reader runs no alarm");
  }
}

export class PlayerExit extends WorkerEntrypoint<ReaderEnv> {
  async read(player: string, nonce: string): Promise<Reading> {
    const { MUSIC_BOT: bots, MUSIC_GUILD_ID: guild = "", MUSIC_POOL_SIZE: pool = null, CF_VERSION_METADATA: version } = this.env;
    if (!SNOWFLAKE.test(guild)) throw Error("no guild to compare the player with");
    const slot = SLOTS.find((slot) => bots.idFromName(`${guild}:${slot}`).toString() === player) ?? null;
    return { nonce, version: version?.id ?? null, pool, slot, state: slot === null ? null : await bots.getByName(`${guild}:${slot}`).state() };
  }
}

export default { fetch: () => new Response(null, { status: 404 }) } satisfies ExportedHandler;
