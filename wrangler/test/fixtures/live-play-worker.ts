// The music Worker for the music-worker live-play test: the real GuildMusic, MusicControl and
// MusicBot behind forwardControl on a loopback port. Only Discord, NNTune and the container
// runtime are faked; the container's control port is the Rust test's in-process app.
import { createServer } from "node:http";
import { DatabaseSync } from "node:sqlite";
import { GuildMusic, type MusicEnv } from "../../src/music/guild.ts";
import { MusicControl } from "../../src/music/index.ts";
import { MusicBot } from "../../src/music/bot.ts";
import { forwardControl } from "../../src/music-bridge.ts";

const [launchUrl, nntune] = process.argv.slice(2) as [string, "live" | "503" | "timeout"];
const GUILD = process.env.MUSIC_GUILD_ID!;
const loopback = globalThis.fetch;

globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
  const url = new URL(input instanceof Request ? input.url : input);
  if (url.href === "https://api.nntune.com/v1/live-requests") {
    const { mbid } = JSON.parse(String(init?.body));
    if (nntune === "503") return new Response(null, { status: 503 });
    if (nntune === "timeout") return new Promise((_, reject) => init?.signal?.addEventListener("abort", () => reject(init.signal!.reason)));
    return Response.json({ status: "live", request_id: "r", track: { id: mbid, title: "Fresh", artist: "Band", album: "Album", duration_ms: 1000 } });
  }
  const voice = url.href.match(/^https:\/\/discord\.com\/api\/v10\/guilds\/\d+\/voice-states\/(\d+)$/);
  if (voice) return Response.json({ user_id: voice[1], channel_id: process.env.MUSIC_CHANNEL_ID });
  // The room, server and member reads of the start check in #3423. They let every member use music.
  const path = url.origin === "https://discord.com" ? url.pathname.replace("/api/v10", "") : "";
  const bits = String((1n << 10n) | (1n << 20n) | (1n << 31n));
  if (path === `/channels/${process.env.MUSIC_CHANNEL_ID}`) return Response.json({ guild_id: GUILD, permission_overwrites: [] });
  if (path === `/guilds/${GUILD}`) return Response.json({ owner_id: "1", roles: [{ id: GUILD, permissions: bits }] });
  if (path.startsWith(`/guilds/${GUILD}/members/`)) return Response.json({ roles: [] });
  throw Error(`unexpected fetch ${url.href}`);
}) as typeof fetch;

const db = new DatabaseSync(":memory:");
const sql = { exec: (query: string, ...args: (string | number | null)[]) => {
  const rows = db.prepare(query).all(...args);
  return { toArray: () => rows, one: () => rows[0] };
} };
const values = new Map<string, unknown>();
const put = async (key: string | Record<string, unknown>, value?: unknown) => {
  for (const [k, v] of Object.entries(typeof key === "string" ? { [key]: value } : key)) values.set(k, v);
};
let container = "";
const runtime = {
  running: false,
  getTcpPort: () => ({ fetch: (url: string, init: RequestInit) => loopback(url.replace("http://music", container), init) }),
};
const env = {
  MUSIC_GUILD_ID: GUILD, MUSIC_CONTROL_HMAC: process.env.MUSIC_CONTROL_HMAC, MUSIC_POOL_SIZE: "1", MUSIC_BOT_TOKEN_1: "token-1",
  NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com", NNTUNE_API_KEY: "ntk_fixture",
  GUILD_MUSIC: { idFromName: (name: string) => ({ name }), getByName: () => guild },
  MUSIC_BOT: { getByName: () => bot },
} as unknown as MusicEnv;
// The SDK's start is the one container step replaced: the Rust test starts its app with the launch's env.
const bot = Object.assign(Object.create(MusicBot.prototype), {
  stopped: 0, env, ctx: { container: runtime, storage: { get: async (key: string) => values.get(key), put, delete: async (key: string) => values.delete(key) } },
  renewActivityTimeout: () => {},
  destroy: async () => { runtime.running = false; },
  startAndWaitForPorts: async ({ startOptions }: { startOptions: { envVars: Record<string, string> } }) => {
    container = await (await loopback(launchUrl, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(startOptions.envVars) })).text();
    runtime.running = true;
  },
}) as MusicBot;
const guild = new GuildMusic({
  storage: { sql, transactionSync: <T>(run: () => T) => run(), getAlarm: async () => null, setAlarm: async () => {} },
  id: { equals: (other: { name: string }) => other.name === GUILD },
} as unknown as DurableObjectState, env);
const control = new MusicControl({} as ExecutionContext, env as never);

const server = createServer((incoming, outgoing) => {
  void (async () => {
    const chunks: Buffer[] = [];
    for await (const chunk of incoming) chunks.push(chunk as Buffer);
    const request = new Request(`https://two-music.internal${incoming.url}`, {
      method: incoming.method, body: Buffer.concat(chunks),
      headers: Object.entries(incoming.headers).flatMap(([name, value]) => typeof value === "string" ? [[name, value]] : []),
    });
    const response = await forwardControl(request, control as unknown as Fetcher, "https://two-music.internal");
    outgoing.writeHead(response.status, Object.fromEntries(response.headers));
    outgoing.end(Buffer.from(await response.arrayBuffer()));
  })().catch((error: unknown) => {
    if (!outgoing.headersSent) outgoing.writeHead(500).end(String(error));
  });
});
server.listen(0, "127.0.0.1", () => {
  const address = server.address();
  if (address && typeof address === "object") console.log(address.port);
});
