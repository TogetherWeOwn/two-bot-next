import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { setTimeout as sleep } from "node:timers/promises";
import { build } from "esbuild";
import { ACTIONS_PATH, MAX_IN_FLIGHT, RECEIVER_PORT } from "../src/internal-actions.ts";
import { body, request as snapshotRequest, scope, signature, snapshot, snapshotStaging } from "./fixtures/live-snapshot-peer.ts";

// The runtime `wrangler dev` uses, as in ops-proxy-nested-gate.test.ts.
const { Miniflare, Response: Answer, convertV4MiniflareOptions } =
  createRequire(import.meta.resolve("wrangler"))("miniflare") as typeof import("miniflare");

// Real workerd input gates: a mocked gate is a plain call, so it cannot see the
// gate hold back a timer that was made before it opened.
const DEADLINE_MS = 800;
const LATE_MS = 400;
const SETTLE_MS = 9_000;
const SCRAPE = "synthetic-scrape-token-not-a-secret-00001";
const CONTROL = "synthetic-control-token-not-a-secret-0001";
const MUSIC_PATH = "/internal/music/humans-present";

const fixture = `
import worker, { MusicCallback, TwoBotContainer as Bot } from "./index.ts";
export { MusicOutbound } from "./index.ts";
const lines = [];
let built = 0;
const write = console.warn.bind(console);
console.warn = (...args) => { lines.push(args.map(String).join(" ")); write(...args); };
let lateSignals = 0, lateTimers = 0;
const { setTimeout: later } = globalThis, timeout = AbortSignal.timeout.bind(AbortSignal);
AbortSignal.timeout = (ms) => timeout(lateSignals > 0 && lateSignals-- ? ms + ${LATE_MS} : ms);
globalThis.setTimeout = (run, ms, ...args) => {
  const late = lateTimers > 0 && ms > ${DEADLINE_MS / 2} && ms <= ${DEADLINE_MS} && lateTimers--;
  return later(run, late ? ms + ${LATE_MS} : ms, ...args);
};
export class TwoBotContainer extends Bot {
  constructor(ctx, env) {
    built++;
    const container = {
      running: false,
      start() { this.running = true; },
      async destroy() { this.running = false; },
      async setInactivityTimeout() {},
      async interceptOutboundHttp() {},
      getTcpPort: (port) => ({ fetch(input, init) {
        const request = new Request(input, init);
        const url = new URL(request.url);
        url.port = port;
        return fetch(new Request(url, request));
      } }),
    };
    Object.defineProperty(ctx, "container", { value: container });
    super(ctx, env);
  }
}
export default {
  ...worker,
  fetch(request, env, ctx) {
    const { pathname } = new URL(request.url);
    if (pathname === "/fixture") return Response.json({ lines, built });
    // The Worker makes one signal for the upload and one for the forward, then one timer.
    if (request.headers.has("fixture-late-worker")) [lateSignals, lateTimers] = [2, 1];
    const stale = request.headers.get("fixture-deployment");
    if (stale) env = { ...env, CF_VERSION_METADATA: { id: stale } };
    if (pathname.startsWith("/internal/music/")) return new MusicCallback(ctx, env).fetch(request);
    return worker.fetch(request, env, ctx);
  },
};`;

const bundled = build({
  stdin: { contents: fixture, resolveDir: new URL("../src", import.meta.url).pathname, loader: "js" },
  bundle: true, write: false, format: "esm", platform: "neutral", mainFields: ["module", "main"],
  external: ["cloudflare:*", "node:*"],
  plugins: [{ name: "fixture", setup(setup) {
    // Only the redirect lookup reads a database, and no request here reaches it.
    setup.onResolve({ filter: /^pg$/ }, () => ({ path: "pg", namespace: "empty" }));
    setup.onLoad({ filter: /.*/, namespace: "empty" }, () => ({ contents: "export class Client {} export class Pool {} export default {};" }));
    setup.onLoad({ filter: /\/src\/(internal-actions|music-bridge)\.ts$/ }, async ({ path }) => {
      const source = await readFile(path, "utf8");
      const contents = source.replace(/((?:LIVE_SNAPSHOT|FORWARD)_TIMEOUT_MS) = (?:2_250|10_000);/, `$1 = ${DEADLINE_MS};`);
      assert.notEqual(contents, source, `${path} still declares the deadline`);
      return { contents, loader: "ts" };
    });
  } }],
});

interface Route {
  name: string;
  path: string;
  port: number;
  headers: Record<string, string>;
  body: string;
  reply: unknown;
  assertTimedOut: (status: number, text: string) => void;
}

const ROUTES: Route[] = [{
  name: "a live snapshot", path: ACTIONS_PATH, port: RECEIVER_PORT, body,
  headers: Object.fromEntries(snapshotRequest().headers), reply: snapshot,
  assertTimedOut(status, text) {
    assert.equal(status, 504);
    assert.deepEqual(JSON.parse(text).error, { code: "upstream_timeout", message: "request refused", retryable: true });
  },
}, {
  name: "a music callback", path: MUSIC_PATH, port: 8080, body: "{}",
  headers: { "content-type": "application/json", "x-music-nonce": "synthetic-nonce" }, reply: { present: true },
  assertTimedOut(status, text) { assert.deepEqual([status, text], [503, ""]); },
}];

type Stall = "fetch" | "body" | "refuse";

async function harness(t: TestContext, admitted = true) {
  const stalls = new Map<string, Stall>();
  const seen: { path: string; port: string }[] = [];
  const staging = snapshotStaging("deployment-A", 1, true);
  const mf = new Miniflare(convertV4MiniflareOptions({
    modules: true,
    script: (await bundled).outputFiles[0]!.text,
    compatibilityDate: "2026-09-29",
    compatibilityFlags: ["nodejs_compat", "nodejs_compat_do_not_populate_process_env"],
    durableObjects: { TWO_BOT: { className: "TwoBotContainer", useSQLite: true } },
    serviceBindings: { MUSIC_CONTROL: () => new Answer(null, { status: 503 }) },
    bindings: {
      ...staging.env, CF_VERSION_METADATA: { id: "deployment-A" }, METRICS_SCRAPE_TOKEN: SCRAPE, OWNERSHIP_CONTROL_TOKEN: CONTROL,
      DISCORD_TOKEN: "synthetic-discord-token", DATABASE_URL: "synthetic-database-value",
      BOT_PORT: "8080", KEEPALIVE_SECONDS: "3600", TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: "ab".repeat(32),
      INTERNAL_ACTIONS_INGRESS: "1", TWO_INTERNAL_ACTIONS: "1", TWO_INTERNAL_KEYS: `synthetic-key:${"ab".repeat(32)}`,
      TWO_INTERNAL_CALLERS: "synthetic-key:website-staging", TWO_INTERNAL_CHANNEL_KEYS: "smoke-throwaway:222333444555666777",
    },
    outboundService: async (request: Request) => {
      const { pathname: path, port } = new URL(request.url);
      seen.push({ path, port });
      const headers = { "content-type": "application/json" };
      const route = ROUTES.find((one) => one.path === path);
      if (path === ACTIONS_PATH && request.headers.get("x-two-signature") !== signature(await request.text())) {
        return new Answer(null, { status: 401 });
      }
      const stall = stalls.get(path);
      if (stall === "fetch") return new Promise<never>(() => {});
      if (stall === "body") {
        return new Answer(new ReadableStream({
          start(controller) { controller.enqueue(new TextEncoder().encode('{"v":1,')); },
        }), { headers });
      }
      if (stall === "refuse") return new Answer("{}", { status: 503, headers });
      return new Answer(JSON.stringify(route ? route.reply : { ready: true }), { headers });
    },
  }));
  t.after(() => mf.dispose());
  let serial = 0;
  const call = async (path: string, headers: Record<string, string> = {}, payload?: string) => {
    const started = performance.now();
    const response = await mf.dispatchFetch(`http://worker${path}`, {
      method: payload ? "POST" : "GET", body: payload, signal: AbortSignal.timeout(SETTLE_MS),
      headers: { "cf-connecting-ip": `192.0.2.${++serial}`, ...headers },
    });
    return { status: response.status, text: await response.text(), ms: performance.now() - started };
  };
  const read = () => call("/ops/gateway", { authorization: `Bearer ${SCRAPE}` });
  const send = (route: Route, headers: Record<string, string> = {}) =>
    call(route.path, { ...route.headers, ...headers }, route.body);
  const control = (path: string, change: object) => call(path, { authorization: `Bearer ${CONTROL}` }, JSON.stringify(change));
  const takeover = (expectedEpoch: number) =>
    control("/internal/ownership", { action: "takeover", expectedEpoch, actor: "fixture" });
  const state = async () => await (await mf.dispatchFetch("http://worker/fixture")).json() as { lines: string[]; built: number };
  const built = async () => (await state()).built;
  const received = (route: Route) => seen.filter((one) => one.path === route.path).length;
  const reached = async (route: Route, count: number, sent: ReturnType<typeof send>) => {
    let outcome = "";
    void sent.then(({ status, text }) => { outcome = `was answered ${status} ${text}`; }, (error) => { outcome = `failed: ${error}`; });
    while (received(route) < count && !outcome) await sleep(5);
    assert.ok(received(route) >= count, `the receiver got ${received(route)} of ${count} calls to ${route.path} before the request ${outcome}`);
  };
  const admit = async () => {
    assert.equal((await takeover(0)).status, 200);
    const { environment, runId, runAttempt, expiresAt, deploymentId, sha, epoch } = staging.stagingUse;
    assert.equal((await control("/internal/staging-use", {
      action: "acquire", environment, runId, runAttempt, expiresAt, deploymentId, sha, expectedEpoch: epoch,
    })).status, 200);
    assert.equal((await call("/health")).status, 200);
  };
  if (admitted) await admit();
  return { stalls, seen, read, send, takeover, admit, state, built, received, reached };
}

type Sent = Awaited<ReturnType<Awaited<ReturnType<typeof harness>>["send"]>>;

function assertAnswered(route: Route, sent: Sent) {
  assert.equal(sent.status, 200, sent.text);
  assert.deepEqual(JSON.parse(sent.text), route.reply);
}

function assertTimedOut(route: Route, sent: Sent) {
  route.assertTimedOut(sent.status, sent.text);
  assert.ok(sent.ms >= DEADLINE_MS - 50 && sent.ms < DEADLINE_MS + 1_000, `answered at its deadline, not ${sent.ms} ms`);
}

for (const route of ROUTES) {
  for (const stall of ["fetch", "body"] as const) {
    test(`workerd: ${route.name} whose ${stall} stalls frees the object at its deadline`, async (t) => {
      const h = await harness(t);
      assertAnswered(route, await h.send(route));

      h.stalls.set(route.path, stall);
      const stalled = h.send(route);
      await h.reached(route, 2, stalled);
      const queued = h.read();
      assertTimedOut(route, await stalled);
      const read = await queued;
      assert.equal(read.status, 200);
      assert.ok(read.ms < DEADLINE_MS + 1_000, `the queued read waited ${read.ms} ms`);

      h.stalls.clear();
      assertAnswered(route, await h.send(route));
      assert.ok(h.seen.filter((one) => one.path === route.path).every((one) => one.port === String(route.port)));
      assert.equal(await h.built(), 1, "the object was never reset");
    });
  }

  test(`workerd: ${route.name} that waits for the object keeps its own deadline`, async (t) => {
    const h = await harness(t);
    h.stalls.set(route.path, "fetch");
    const first = h.send(route);
    await sleep(DEADLINE_MS / 2);
    const second = h.send(route);
    assertTimedOut(route, await first);
    assertTimedOut(route, await second);
    assert.equal(h.received(route), 2, "the second was sent with the time it had left");
    const read = await h.read();
    assert.equal(read.status, 200);
    assert.ok(read.ms < DEADLINE_MS / 4, `the object was held ${read.ms} ms past the second deadline`);
    h.stalls.clear();
    assertAnswered(route, await h.send(route));
    assert.equal(await h.built(), 1);
  });

  test(`workerd: ownership still fences ${route.name}`, async (t) => {
    const h = await harness(t, false);
    assert.equal((await h.send(route)).status, 503);
    await h.admit();
    assert.equal((await h.send(route, { "fixture-deployment": "deployment-B" })).status, 503);
    assert.equal(h.received(route), 0, "neither a missing owner nor a stale deployment reaches the receiver");

    h.stalls.set(route.path, "fetch");
    const stalled = h.send(route);
    await h.reached(route, 1, stalled);
    const change = await h.takeover(7);
    assert.equal(change.status, 409, "a stale epoch is still refused");
    assert.ok(change.ms > DEADLINE_MS / 2, "the change waited for the call in flight");
    assertTimedOut(route, await stalled);
    assert.equal(await h.built(), 1);
  });
}

test("workerd: a live snapshot is one 504 even when the object reaches the deadline first", async (t) => {
  const [route] = ROUTES as [Route];
  const h = await harness(t);
  for (const stall of ["fetch", "body"] as const) {
    h.stalls.set(route.path, stall);
    const id = `01ARZ3NDEKTSV4RRFFQ69G5F${stall === "fetch" ? "AA" : "BB"}`;
    const sent = await h.send(route, { "x-request-id": id, "fixture-late-worker": "1" });
    assertTimedOut(route, sent);
    assert.ok(sent.ms < DEADLINE_MS + LATE_MS, `the object answered first, not ${sent.ms} ms`);
    const logged = (await h.state()).lines.filter((line) => line.includes(id) && line.includes("upstream_timeout"));
    assert.equal(logged.length, 1, "one timeout in the log");
  }
  h.stalls.set(route.path, "refuse");
  const refused = await h.send(route);
  assert.deepEqual([refused.status, JSON.parse(refused.text).error.code], [503, "unavailable"], "a receiver's own 503 is not a timeout");
  assert.equal(await h.built(), 1);
});

test("workerd: stalled snapshots give their capacity back", async (t) => {
  const [route] = ROUTES as [Route];
  const h = await harness(t);
  h.stalls.set(route.path, "fetch");
  for (let sent = 0; sent <= MAX_IN_FLIGHT; sent++) assertTimedOut(route, await h.send(route));
  assert.equal(h.received(route), MAX_IN_FLIGHT + 1, "every one of them held a slot in the object");
  const burst = await Promise.all(Array.from({ length: MAX_IN_FLIGHT + 1 }, () => h.send(route)));
  assert.deepEqual(burst.map((sent) => sent.status).sort(), [429, ...Array(MAX_IN_FLIGHT).fill(504)]);
  h.stalls.clear();
  assert.equal((await h.read()).status, 200);
  assertAnswered(route, await h.send(route));
  assert.equal(await h.built(), 1);
});
