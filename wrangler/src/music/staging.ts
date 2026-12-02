import { Container } from "@cloudflare/containers";

interface Env {
  MUSIC_BOT: DurableObjectNamespace<MusicBot>;
  MUSIC_SMOKE_AUTH: string;
  MUSIC_STAGING_DISCORD_TOKEN: string;
  MUSIC_STAGING_GUILD_ID: string;
  MUSIC_STAGING_CHANNEL_ID: string;
  MUSIC_STAGING_IDENTITY: string;
  MUSIC_STAGING_APPLICATION_ID: string;
  MUSIC_STAGING_RUN_ID: string;
}

export class MusicBot extends Container<Env> {
  override defaultPort = 8080;
  override sleepAfter = "2m";
  override enableInternet = true;

  async smoke(): Promise<Response> {
    await this.startAndWaitForPorts({ startOptions: { envVars: {
      MUSIC_STAGING_DISCORD_TOKEN: this.env.MUSIC_STAGING_DISCORD_TOKEN,
      MUSIC_STAGING_GUILD_ID: this.env.MUSIC_STAGING_GUILD_ID,
      MUSIC_STAGING_CHANNEL_ID: this.env.MUSIC_STAGING_CHANNEL_ID,
      MUSIC_STAGING_APPLICATION_ID: this.env.MUSIC_STAGING_APPLICATION_ID,
      MUSIC_STAGING_RUN_ID: this.env.MUSIC_STAGING_RUN_ID,
    } } });
    const receipt = await this.containerFetch("http://container/receipt");
    if (receipt.headers.get("x-music-run-id") !== this.env.MUSIC_STAGING_RUN_ID) {
      await receipt.body?.cancel();
      return new Response(null, { status: 409 });
    }
    return receipt;
  }
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    if (request.method !== "POST" || new URL(request.url).pathname !== "/smoke") {
      return new Response(null, { status: 404 });
    }
    const expected = env.MUSIC_SMOKE_AUTH;
    const supplied = /^Bearer ([a-f0-9]{64})$/.exec(request.headers.get("authorization") ?? "")?.[1];
    const encode = (value: string) => new TextEncoder().encode(value);
    if (!supplied || !/^[a-f0-9]{64}$/.test(expected) ||
      !crypto.subtle.timingSafeEqual(encode(supplied), encode(expected))) {
      return new Response(null, { status: 401 });
    }
    if (env.MUSIC_STAGING_IDENTITY !== "s1" && env.MUSIC_STAGING_IDENTITY !== "s2") {
      return new Response(null, { status: 503 });
    }
    return env.MUSIC_BOT.getByName(env.MUSIC_STAGING_IDENTITY).smoke();
  },
} satisfies ExportedHandler<Env>;
