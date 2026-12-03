import assert from "node:assert/strict";
import { test } from "node:test";
import { MusicCallback, musicOutbound, TwoBotContainer } from "../src/index.ts";
import { FORWARD_TIMEOUT_MS, MUSIC_HOST } from "../src/music-bridge.ts";
import { deploymentId } from "../src/ownership.ts";

const HMAC = "ab".repeat(32); // a fixture key, not a credential

function recorder(response = () => Response.json({ ok: true })) {
  const seen: Request[] = [];
  return { seen, fetch: async (request: Request) => { seen.push(request); return response(); } } as unknown as Fetcher & { seen: Request[] };
}

test("the two-bot container reaches music only through the gated outbound host", async () => {
  // Dark module load: no interception is registered, so container startup is unchanged.
  assert.equal(TwoBotContainer.outboundByHost, undefined);
  const worker = globalThis as { __WORKER_ENV__?: object };
  // Enabled with a key but no MUSIC_CONTROL binding: still dark.
  worker.__WORKER_ENV__ = { TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: HMAC };
  assert.equal((await import(`../src/index.ts?unbound`)).TwoBotContainer.outboundByHost, undefined);
  worker.__WORKER_ENV__ = { TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: HMAC, MUSIC_CONTROL: "two-music" };
  assert.equal((await import(`../src/index.ts?plain`)).TwoBotContainer.outboundByHost, undefined);
  worker.__WORKER_ENV__ = { TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: [HMAC], MUSIC_CONTROL: recorder() };
  assert.equal((await import(`../src/index.ts?json`)).TwoBotContainer.outboundByHost, undefined);
  worker.__WORKER_ENV__ = { TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: HMAC, MUSIC_CONTROL: recorder() };
  const enabled = await import(`../src/index.ts?enabled`);
  assert.deepEqual(enabled.TwoBotContainer.outboundByHost, { [MUSIC_HOST]: enabled.musicOutbound });
  const target = recorder();
  const call = (env: object) => musicOutbound(new Request("http://music.internal/internal/search", { method: "POST", body: "{}" }), env as never);
  for (const flag of [undefined, "0", "true", " 1"]) {
    assert.equal((await call({ TWO_MUSIC_ENABLED: flag, MUSIC_CONTROL_HMAC: HMAC, MUSIC_CONTROL: target })).status, 503);
  }
  assert.equal((await call({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: HMAC })).status, 503);
  for (const key of [undefined, "", "AB".repeat(32), "ab".repeat(31)]) { // enabled without a usable key stays dark
    assert.equal((await call({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: key, MUSIC_CONTROL: target })).status, 503);
  }
  assert.equal(target.seen.length, 0);
  assert.equal((await call({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: HMAC, MUSIC_CONTROL: target })).status, 200);
  assert.equal(target.seen[0]!.url, "https://two-music.internal/internal/search");
});

test("music callbacks enter only the fenced Durable Object route", async (t) => {
  const seen: Request[] = [];
  const env = (flag?: string, control: unknown = recorder()) => ({
    TWO_MUSIC_ENABLED: flag, MUSIC_CONTROL_HMAC: HMAC, MUSIC_CONTROL: control, CF_VERSION_METADATA: { id: "version-1" },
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
  // Enabled with a key but no callable MUSIC_CONTROL binding (absent, or a plain var): dark.
  for (const control of [null, "two-music"]) {
    assert.equal((await new MusicCallback({} as ExecutionContext, env("1", control) as never).fetch(request())).status, 404);
  }
  assert.equal((await new MusicCallback({} as ExecutionContext, env("1") as never).fetch(new Request("https://x/ops/config"))).status, 404);
  assert.equal(seen.length, 0);
  assert.equal((await new MusicCallback({} as ExecutionContext, env("1") as never).fetch(request())).status, 204);
  assert.equal(seen[0]!.headers.get("x-two-bot-deployment-id"), deploymentId("version-1"));
  const stamped = Number(seen[0]!.headers.get("x-two-music-deadline")) - Date.now();
  assert.ok(stamped > FORWARD_TIMEOUT_MS - 1_000 && stamped <= FORWARD_TIMEOUT_MS, String(stamped));
  // A callback queued behind the Durable Object's input gate answers 503 at the deadline.
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const queued = { ...env("1"), TWO_BOT: { getByName: () => ({ fetch: () => new Promise<Response>(() => {}) }) } };
  const pending = new MusicCallback({} as ExecutionContext, queued as never).fetch(request());
  t.mock.timers.tick(10_000);
  assert.equal((await pending).status, 503);
});

test("the fenced callback reaches only an already-running container", async () => {
  const ports: number[] = [];
  const runtime = { running: true, start: () => assert.fail("a callback must never start the container"),
    getTcpPort: (port: number) => (ports.push(port), recorder(() => new Response("ok", { status: 202 }))) };
  const callback = (flag: string, onFence: () => unknown = () => {}, deadline = String(Date.now() + 10_000), control: unknown = recorder()) =>
    (Object.assign(Object.create(TwoBotContainer.prototype), {
      env: { TWO_MUSIC_ENABLED: flag, MUSIC_CONTROL_HMAC: HMAC, MUSIC_CONTROL: control }, ctx: { container: runtime }, defaultPort: 8080, id: () => "d",
      ownership: { require: async () => onFence() }, owned: async (operation: () => Promise<Response>) => operation(),
    }) as { musicCallback(request: Request): Promise<Response> }).musicCallback(new Request("http://c/internal/music/confirm",
      { method: "POST", body: "{}", headers: { cookie: "c", "x-two-music-deadline": deadline } }));
  assert.equal((await callback("0")).status, 404);
  for (const control of [null, "two-music"]) assert.equal((await callback("1", undefined, undefined, control)).status, 404);
  assert.deepEqual(ports, []);
  const relayed = await callback("1");
  assert.deepEqual([relayed.status, await relayed.text(), ports], [202, "ok", [8080]]);
  // The process exits between admission and forwarding: refuse, never restart.
  assert.equal((await callback("1", () => { runtime.running = false; })).status, 503);
  runtime.running = true;
  // A missing or spent deadline, or one that expires while queued at the gate, never dispatches.
  for (const deadline of ["", "x", String(Date.now() - 1)]) assert.equal((await callback("1", () => {}, deadline)).status, 503);
  const queued = callback("1", () => new Promise((resolve) => setTimeout(resolve, 80)), String(Date.now() + 30));
  assert.equal((await queued).status, 503);
  await new Promise((resolve) => setTimeout(resolve, 100));
  assert.deepEqual(ports, [8080]);
});

test("a callback that expires at the real gate takes no ownership check and leaves no rejection", async () => {
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  let gate = held; // another caller holds the Durable Object's input gate
  const checks: string[] = [];
  const container = Object.assign(Object.create(TwoBotContainer.prototype), {
    env: { TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: HMAC, MUSIC_CONTROL: recorder() }, defaultPort: 8080, id: () => "d",
    initialization: Promise.resolve(), recoveryFailed: false, boundedStaging: () => false,
    ctx: {
      container: { running: true, getTcpPort: () => assert.fail("an expired callback must never dispatch") },
      blockConcurrencyWhile: async <T>(run: () => Promise<T>) => {
        const turn = gate.then(run);
        gate = turn.then(() => {}, () => {});
        return turn;
      },
    },
    ownership: { require: async (id: string) => { checks.push(id); } },
  }) as { musicCallback(request: Request): Promise<Response> };
  // The gate's own fence read outlives the deadline: no staging admission or deployment read starts.
  const staging: string[] = [];
  const slow = Object.assign(Object.create(container), {
    boundedStaging: () => true, requireStagingUse: async () => { staging.push("use"); return {}; },
    ctx: { ...(container as unknown as { ctx: object }).ctx, blockConcurrencyWhile: async <T>(run: () => Promise<T>) => run() },
    ownership: { require: async (id: string) => { checks.push(id); await new Promise((resolve) => setTimeout(resolve, 50)); } },
  }) as { musicCallback(request: Request): Promise<Response> };
  const unhandled: unknown[] = [];
  const onUnhandled = (reason: unknown) => unhandled.push(reason);
  process.on("unhandledRejection", onUnhandled);
  // AbortSignal.timeout's timer is unref'd on Node 22; keep the loop alive while a call waits only on it.
  const keepAlive = setInterval(() => {}, 1_000);
  try {
    const queued = container.musicCallback(new Request("http://c/internal/music/confirm",
      { method: "POST", body: "{}", headers: { "x-two-music-deadline": String(Date.now() + 30) } }));
    assert.equal((await queued).status, 503);
    release();
    await gate;
    await new Promise((resolve) => setTimeout(resolve, 10));
    assert.deepEqual([checks, unhandled], [[], []]);
    const late = slow.musicCallback(new Request("http://c/internal/music/confirm",
      { method: "POST", body: "{}", headers: { "x-two-music-deadline": String(Date.now() + 20) } }));
    assert.equal((await late).status, 503);
    await new Promise((resolve) => setTimeout(resolve, 80));
    assert.deepEqual([checks, staging, unhandled], [["d"], [], []]);
    // Staging admission itself outlives the deadline: no second staging check follows.
    const admission = Object.assign(Object.create(slow), {
      ownership: { require: async (id: string) => { checks.push(id); } },
      requireStagingUse: async () => { staging.push("use"); await new Promise((resolve) => setTimeout(resolve, 50)); return {}; },
    }) as { musicCallback(request: Request): Promise<Response> };
    const admittedLate = admission.musicCallback(new Request("http://c/internal/music/confirm",
      { method: "POST", body: "{}", headers: { "x-two-music-deadline": String(Date.now() + 20) } }));
    assert.equal((await admittedLate).status, 503);
    await new Promise((resolve) => setTimeout(resolve, 80));
    assert.deepEqual([checks, staging, unhandled], [["d", "d"], ["use"], []]);
    checks.length = 0;
    staging.length = 0;
    // The gate resumes after the deadline but before the abort timer fires: the clock still refuses.
    const stalled = Object.assign(Object.create(container), {
      ctx: { ...(container as unknown as { ctx: object }).ctx, blockConcurrencyWhile: async <T>(run: () => Promise<T>) => {
        for (const end = Date.now() + 40; Date.now() < end;); // the event loop cannot run the timer
        return run();
      } },
    }) as { musicCallback(request: Request): Promise<Response> };
    const resumed = stalled.musicCallback(new Request("http://c/internal/music/confirm",
      { method: "POST", body: "{}", headers: { "x-two-music-deadline": String(Date.now() + 20) } }));
    assert.equal((await resumed).status, 503);
    await new Promise((resolve) => setTimeout(resolve, 10));
    assert.deepEqual([checks, staging, unhandled], [[], [], []]);
    // The deadline passes during the deployment read while the abort timer is still pending.
    const sends: string[] = [];
    const readLate = Object.assign(Object.create(container), {
      ctx: { ...(container as unknown as { ctx: object }).ctx,
        container: { running: true, getTcpPort: () => recorder(() => (sends.push("send"), new Response(null, { status: 204 }))) } },
      ownership: { require: async (id: string, caller?: string) => {
        checks.push(id);
        if (caller !== undefined) for (const end = Date.now() + 40; Date.now() < end;); // the timer cannot run
      } },
    }) as { musicCallback(request: Request): Promise<Response> };
    const lateRead = readLate.musicCallback(new Request("http://c/internal/music/confirm",
      { method: "POST", body: "{}", headers: { "x-two-music-deadline": String(Date.now() + 20) } }));
    assert.equal((await lateRead).status, 503);
    await new Promise((resolve) => setTimeout(resolve, 10));
    assert.deepEqual([checks, sends, unhandled], [["d", "d"], [], []]);
  } finally {
    clearInterval(keepAlive);
    process.off("unhandledRejection", onUnhandled);
  }
});

test("the container's own fetch routes the music prefix to the fenced callback", async () => {
  const routed: string[] = [];
  const container = Object.assign(Object.create(TwoBotContainer.prototype), {
    musicCallback: async (request: Request) => (routed.push(new URL(request.url).pathname), new Response(null, { status: 202 })),
  }) as { fetch(request: Request): Promise<Response> };
  const response = await container.fetch(new Request("http://c/internal/music/humans-present", { method: "POST" }));
  assert.deepEqual([response.status, routed], [202, ["/internal/music/humans-present"]]);
});
