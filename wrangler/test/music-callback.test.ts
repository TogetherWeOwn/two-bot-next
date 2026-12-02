import assert from "node:assert/strict";
import { test } from "node:test";
import { MusicCallback, musicOutbound, TwoBotContainer } from "../src/index.ts";
import { MUSIC_HOST } from "../src/music-bridge.ts";

function recorder(response = () => Response.json({ ok: true })) {
  const seen: Request[] = [];
  return { seen, fetch: async (request: Request) => { seen.push(request); return response(); } } as unknown as Fetcher & { seen: Request[] };
}

test("the two-bot container reaches music only through the gated outbound host", async () => {
  // Dark module load: no interception is registered, so container startup is unchanged.
  assert.equal(TwoBotContainer.outboundByHost, undefined);
  (globalThis as { __WORKER_ENV__?: object }).__WORKER_ENV__ = { TWO_MUSIC_ENABLED: "1" };
  const enabled = await import(`../src/index.ts?enabled`);
  assert.deepEqual(enabled.TwoBotContainer.outboundByHost, { [MUSIC_HOST]: enabled.musicOutbound });
  const target = recorder();
  const call = (env: object) => musicOutbound(new Request("http://music.internal/internal/search?q=a"), env as never);
  for (const flag of [undefined, "0", "true", " 1"]) {
    assert.equal((await call({ TWO_MUSIC_ENABLED: flag, MUSIC_CONTROL: target })).status, 503);
  }
  assert.equal((await call({ TWO_MUSIC_ENABLED: "1" })).status, 503);
  assert.equal(target.seen.length, 0);
  assert.equal((await call({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL: target })).status, 200);
  assert.equal(target.seen[0]!.url, "https://two-music.internal/internal/search?q=a");
});

test("music callbacks enter only the fenced Durable Object route", async () => {
  const seen: Request[] = [];
  const env = (flag?: string) => ({
    TWO_MUSIC_ENABLED: flag, CF_VERSION_METADATA: { id: "version-1" },
    TWO_BOT: { getByName: (name: string) => ({ fetch: async (request: Request) => {
      assert.equal(name, "two-bot");
      seen.push(request);
      return new Response(null, { status: 204 });
    } }) },
  });
  const request = () => new Request("https://two-bot.internal/internal/music/humans-present", {
    method: "POST", headers: { "x-two-bot-deployment-id": "spoof" }, body: "{}",
  });
  assert.equal((await new MusicCallback({} as ExecutionContext, env("0") as never).fetch(request())).status, 404);
  assert.equal((await new MusicCallback({} as ExecutionContext, env("1") as never).fetch(new Request("https://x/ops/config"))).status, 404);
  assert.equal(seen.length, 0);
  assert.equal((await new MusicCallback({} as ExecutionContext, env("1") as never).fetch(request())).status, 204);
  assert.notEqual(seen[0]!.headers.get("x-two-bot-deployment-id"), "spoof");
});

test("the fenced callback reaches only an already-running container", async () => {
  const ports: number[] = [];
  const runtime = { running: true, start: () => assert.fail("a callback must never start the container"),
    getTcpPort: (port: number) => (ports.push(port), recorder(() => new Response("ok", { status: 202 }))) };
  const callback = (flag: string, onFence = () => {}) => (Object.assign(Object.create(TwoBotContainer.prototype), {
    env: { TWO_MUSIC_ENABLED: flag }, ctx: { container: runtime }, defaultPort: 8080, id: () => "d",
    ownership: { require: async () => onFence() }, owned: async (operation: () => Promise<Response>) => operation(),
  }) as { musicCallback(request: Request): Promise<Response> }).musicCallback(
    new Request("http://c/internal/music/confirm", { method: "POST", body: "{}", headers: { cookie: "c" } }));
  assert.equal((await callback("0")).status, 404);
  const relayed = await callback("1");
  assert.deepEqual([relayed.status, await relayed.text(), ports], [202, "ok", [8080]]);
  // The process exits between admission and forwarding: refuse, never restart.
  assert.equal((await callback("1", () => { runtime.running = false; })).status, 503);
  assert.deepEqual(ports, [8080]);
});
