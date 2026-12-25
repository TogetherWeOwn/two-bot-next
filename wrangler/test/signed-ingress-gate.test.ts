import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { createHash, createHmac } from "node:crypto";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { setTimeout as sleep } from "node:timers/promises";
import { build } from "esbuild";
import { ACTIONS_PATH, RECEIVER_PORT } from "../src/internal-actions.ts";
import { EVENTSUB_PATH, EVENTSUB_RECEIVER_PORT } from "../src/eventsub.ts";

// The runtime `wrangler dev` uses, as in ops-proxy-nested-gate.test.ts.
const { Miniflare, Response: Answer, convertV4MiniflareOptions } =
  createRequire(import.meta.resolve("wrangler"))("miniflare") as typeof import("miniflare");

// Real workerd input gates: a mocked gate is a plain call, so it cannot see the
// gate hold back a timer that was made before it opened.
const DEADLINE_MS = 1_500;
const LATE_MS = 400;
const SETTLE_MS = 9_000;
const SCRAPE = "synthetic-scrape-token-not-a-secret-00001";
const CONTROL = "synthetic-control-token-not-a-secret-0001";
const SECRET = "synthetic-signing-secret-not-a-secret";
const RELOAD = "synthetic-reload-key-not-a-secret-001";
const REPLY = '{"ok":true,"request_id":"';

const fixture = `
import worker, { TwoBotContainer as Bot } from "./index.ts";
const lines = [];
let built = 0;
for (const level of ["log", "warn", "error"]) {
  const write = console[level].bind(console);
  console[level] = (...args) => { lines.push(args.map(String).join(" ")); write(...args); };
}
let lateSignal = false, lateTimer = false;
const { setTimeout: later } = globalThis, timeout = AbortSignal.timeout.bind(AbortSignal);
AbortSignal.timeout = (ms) => {
  if (!lateSignal || ms !== ${DEADLINE_MS}) return timeout(ms);
  lateSignal = false;
  return timeout(ms + ${LATE_MS});
};
globalThis.setTimeout = (run, ms, ...args) => {
  if (!lateTimer || ms !== ${DEADLINE_MS}) return later(run, ms, ...args);
  lateTimer = false;
  return later(run, ms + ${LATE_MS}, ...args);
};
// For fixture-slow-ownership the clock passes the deadline before the timer fires.
let slowOwnership = false, ahead = 0;
const now = Date.now.bind(Date);
Date.now = () => now() + ahead;
export class TwoBotContainer extends Bot {
  constructor(ctx, env) {
    built++;
    const container = {
      running: false,
      start() { this.running = true; },
      async destroy() { this.running = false; },
      async setInactivityTimeout() {},
      getTcpPort: (port) => ({ fetch(input, init) {
        const request = new Request(input, init);
        const url = new URL(request.url);
        url.port = port;
        return fetch(new Request(url, request));
      } }),
    };
    Object.defineProperty(ctx, "container", { value: container });
    super(ctx, env);
    const require = this.ownership.require.bind(this.ownership);
    this.ownership.require = async (id, ...caller) => {
      const owner = await require(id, ...caller);
      // Admission checks only the object's own deployment. The route then checks the caller's.
      if (caller.length && slowOwnership) [slowOwnership, ahead] = [false, ${DEADLINE_MS}];
      return owner;
    };
  }
}
export default {
  ...worker,
  fetch(request, env, ctx) {
    if (new URL(request.url).pathname === "/fixture") return Response.json({ lines, built });
    if (request.headers.has("fixture-late-worker")) lateSignal = lateTimer = true;
    [slowOwnership, ahead] = [request.headers.has("fixture-slow-ownership"), 0];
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
    setup.onLoad({ filter: /\/src\/(internal-actions|eventsub)\.ts$/ }, async ({ path }) => {
      const source = await readFile(path, "utf8");
      const contents = source.replace("REQUEST_TIMEOUT_MS = 20_000;", `REQUEST_TIMEOUT_MS = ${DEADLINE_MS};`);
      assert.notEqual(contents, source, `${path} still declares the 20-second deadline`);
      return { contents, loader: "ts" };
    });
  } }],
});

const mac = (key: string, text: string) => `sha256=${createHmac("sha256", key).update(text).digest("hex")}`;
const sha256 = (text: string) => createHash("sha256").update(text).digest("hex");

interface Route {
  name: string;
  path: string;
  port: number;
  body: string;
  sign: (body: string) => Record<string, string>;
  verified: (headers: Headers, body: string) => boolean;
  reply: Record<string, unknown>;
}

const ROUTES: Route[] = [{
  name: "a signed action", path: ACTIONS_PATH, port: RECEIVER_PORT,
  body: '{"action":"announcement.post","channel":"smoke-throwaway"}',
  sign: (body) => ({
    "x-two-key-id": "synthetic-key", "x-two-timestamp": "1790000000", "x-two-nonce": "synthetic-nonce-0001",
    "x-two-signature": mac(SECRET, `POST\n${ACTIONS_PATH}\n1790000000\nsynthetic-nonce-0001\n${sha256(body)}`),
  }),
  verified: (headers, body) => headers.get("x-two-signature") === mac(SECRET,
    `POST\n${ACTIONS_PATH}\n${headers.get("x-two-timestamp")}\n${headers.get("x-two-nonce")}\n${sha256(body)}`),
  reply: { result: { message_id: "1" } },
}, {
  name: "an EventSub delivery", path: EVENTSUB_PATH, port: EVENTSUB_RECEIVER_PORT,
  body: '{"subscription":{"type":"stream.online","version":"1"},"event":{}}',
  sign: (body) => ({
    "twitch-eventsub-message-id": "synthetic-delivery-0001", "twitch-eventsub-message-type": "notification",
    "twitch-eventsub-message-timestamp": "2026-10-13T00:00:00.000Z",
    "twitch-eventsub-message-signature": mac(SECRET, `synthetic-delivery-00012026-10-13T00:00:00.000Z${body}`),
  }),
  verified: (headers, body) => headers.get("twitch-eventsub-message-signature") === mac(SECRET,
    `${headers.get("twitch-eventsub-message-id")}${headers.get("twitch-eventsub-message-timestamp")}${body}`) &&
    headers.get("x-two-eventsub-secret") === SECRET && headers.get("x-two-eventsub-signature") === mac(RELOAD,
    `POST\n${EVENTSUB_PATH}\n${headers.get("x-two-eventsub-timestamp")}\n${headers.get("x-two-eventsub-nonce")}\n${headers.get("x-request-id")}\n${sha256(SECRET)}`),
  reply: {},
}];

type Stall = "fetch" | "body" | "refuse";

async function harness(t: TestContext) {
  const stalls = new Map<string, Stall>();
  const seen: { path: string; port: string; id: string | null }[] = [];
  const mf = new Miniflare(convertV4MiniflareOptions({
    modules: true,
    script: (await bundled).outputFiles[0]!.text,
    compatibilityDate: "2026-09-29",
    compatibilityFlags: ["nodejs_compat", "nodejs_compat_do_not_populate_process_env"],
    durableObjects: { TWO_BOT: { className: "TwoBotContainer", useSQLite: true } },
    bindings: {
      CF_VERSION_METADATA: { id: "deployment-A" }, METRICS_SCRAPE_TOKEN: SCRAPE, OWNERSHIP_CONTROL_TOKEN: CONTROL,
      DISCORD_TOKEN: "synthetic-discord-token", DATABASE_URL: "synthetic-database-value",
      GUILD_ID: "111222333444555666", BOT_PORT: "8080", KEEPALIVE_SECONDS: "3600",
      INTERNAL_ACTIONS_INGRESS: "1", TWO_INTERNAL_ACTIONS: "1", TWO_INTERNAL_KEYS: `synthetic-key:${"ab".repeat(32)}`,
      TWO_INTERNAL_CALLERS: "synthetic-key:website-staging", TWO_INTERNAL_CHANNEL_KEYS: "smoke-throwaway:222333444555666777",
      EVENTSUB_INGRESS: "1", TWO_EVENTSUB: "1", TWO_TWITCH_WEBHOOK_SECRET: SECRET, TWO_EVENTSUB_RELOAD_KEY: RELOAD,
    },
    outboundService: async (request: Request) => {
      const { pathname: path, port } = new URL(request.url);
      const id = request.headers.get("x-request-id");
      seen.push({ path, port, id });
      const json = (body: unknown, status = 200) => new Answer(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
      const route = ROUTES.find((one) => one.path === path && String(one.port) === port);
      if (route && !route.verified(request.headers as unknown as Headers, await request.text())) {
        return json({ ok: false, request_id: id, error: { code: "unauthorized", retryable: false } }, 401);
      }
      const stall = stalls.get(path);
      if (stall === "fetch") return new Promise<never>(() => {});
      if (stall === "body") {
        return new Answer(new ReadableStream({
          start(controller) { controller.enqueue(new TextEncoder().encode(REPLY)); },
        }), { headers: { "content-type": "application/json" } });
      }
      if (stall === "refuse") return json({ ok: false, request_id: id, error: { code: "busy", retryable: true } }, 503);
      return json(route ? { ok: true, request_id: id, ...route.reply } : { ready: true });
    },
  }));
  t.after(() => mf.dispose());
  let serial = 0;
  const call = async (path: string, headers: Record<string, string> = {}, body?: string) => {
    const id = `01ARZ3NDEKTSV4RRFFQ69G5F${String(++serial).padStart(2, "0")}`;
    const started = performance.now();
    const response = await mf.dispatchFetch(`http://worker${path}`, {
      method: body ? "POST" : "GET", body, signal: AbortSignal.timeout(SETTLE_MS),
      headers: { authorization: `Bearer ${SCRAPE}`, "cf-connecting-ip": `192.0.2.${serial}`, ...headers, "x-request-id": id },
    });
    const text = await response.text();
    return { id, status: response.status, text, ms: performance.now() - started };
  };
  const send = (route: Route, body = route.body, headers: Record<string, string> = {}) =>
    call(route.path, { "content-type": "application/json", ...route.sign(route.body), ...headers }, body);
  const takeover = (expectedEpoch: number) => call("/internal/ownership", { authorization: `Bearer ${CONTROL}` },
    JSON.stringify({ action: "takeover", expectedEpoch, actor: "fixture" }));
  const state = async () => await (await mf.dispatchFetch("http://worker/fixture")).json() as { lines: string[]; built: number };
  const received = (path: string) => seen.filter((one) => one.path === path).length;
  const reached = async (path: string, count: number, sent: ReturnType<typeof send>) => {
    let outcome = "";
    void sent.then(({ status, text }) => { outcome = `was answered ${status} ${text}`; }, (error) => { outcome = `failed: ${error}`; });
    while (received(path) < count && !outcome) await sleep(5);
    assert.ok(received(path) >= count, `the receiver got ${received(path)} of ${count} calls to ${path} before the request ${outcome}`);
  };
  return { stalls, seen, call, send, takeover, state, reached };
}

type Sent = Awaited<ReturnType<Awaited<ReturnType<typeof harness>>["send"]>>;

function assertAnswered(route: Route, sent: Sent) {
  assert.equal(sent.status, 200, sent.text);
  assert.deepEqual(JSON.parse(sent.text), { ok: true, request_id: sent.id, ...route.reply });
}

function assertTimedOut(sent: Sent) {
  assert.equal(sent.status, 504);
  assert.deepEqual(JSON.parse(sent.text), {
    ok: false, request_id: sent.id, error: { code: "upstream_timeout", message: "request refused", retryable: true },
  });
  assert.ok(sent.ms >= DEADLINE_MS - 50 && sent.ms < DEADLINE_MS + 1_000, `answered at its deadline, not ${sent.ms} ms`);
}

for (const route of ROUTES) {
  for (const stall of ["fetch", "body"] as const) {
    test(`workerd: ${route.name} whose ${stall} stalls frees the object at its deadline`, async (t) => {
      const h = await harness(t);
      assert.equal((await h.takeover(0)).status, 200);
      assert.equal((await h.call("/health")).status, 200);
      assertAnswered(route, await h.send(route));

      h.stalls.set(route.path, stall);
      const stalled = h.send(route);
      await h.reached(route.path, 2, stalled);
      const queued = h.call("/ops/gateway");
      assertTimedOut(await stalled);
      const read = await queued;
      assert.equal(read.status, 200);
      assert.ok(read.ms < DEADLINE_MS + 1_000, `the queued read waited ${read.ms} ms`);

      // With nothing queued, the timer still has to end the call after its caller has gone.
      assertTimedOut(await h.send(route));
      await sleep(300);
      h.stalls.clear();
      assertAnswered(route, await h.send(route));

      const tampered = await h.send(route, route.body.replace("1", "2").replace("smoke", "other"));
      assert.equal(tampered.status, 401);
      assert.equal(JSON.parse(tampered.text).error.code, "unauthorized");
      assert.ok(h.seen.filter((one) => one.path === route.path).every((one) => one.port === String(route.port)));
      assert.equal((await h.state()).built, 1, "the object was never reset");
    });
  }

  test(`workerd: ${route.name} is one 504 even when the object reaches the deadline first`, async (t) => {
    const h = await harness(t);
    await h.takeover(0);
    assert.equal((await h.call("/health")).status, 200);
    for (const stall of ["fetch", "body"] as const) {
      h.stalls.set(route.path, stall);
      const sent = await h.send(route, route.body, { "fixture-late-worker": "1" });
      assertTimedOut(sent);
      assert.ok(sent.ms < DEADLINE_MS + LATE_MS, `the object answered first, not ${sent.ms} ms`);
      const logged = (await h.state()).lines.filter((line) => line.includes(sent.id) && line.includes("upstream_timeout"));
      assert.equal(logged.length, 1, "one timeout in the log");
    }
    h.stalls.set(route.path, "refuse");
    const busy = await h.send(route);
    assert.equal(busy.status, 503);
    assert.deepEqual(JSON.parse(busy.text).error, { code: "busy", message: "request refused", retryable: true },
      "a receiver's own 503 is not a timeout");
    assert.equal((await h.state()).built, 1);
  });

  test(`workerd: ${route.name} that waits for the object keeps its caller's deadline`, async (t) => {
    const h = await harness(t);
    await h.takeover(0);
    assert.equal((await h.call("/health")).status, 200);
    h.stalls.set(route.path, "fetch");
    const first = h.send(route);
    await h.reached(route.path, 1, first);
    await sleep(DEADLINE_MS / 2);
    const second = h.send(route);
    assertTimedOut(await first);
    assertTimedOut(await second);
    assert.equal(h.seen.filter((one) => one.path === route.path).length, 2, "the second was sent with the time it had left");
    // Its caller times out either way, so what shows the time left is when the object is free.
    const read = await h.call("/ops/gateway");
    assert.equal(read.status, 200);
    assert.ok(read.ms < DEADLINE_MS / 4, `the object was held ${read.ms} ms past the caller's deadline`);
    h.stalls.clear();
    assertAnswered(route, await h.send(route));
    assert.equal((await h.state()).built, 1);
  });

  test(`workerd: ${route.name} whose deadline passes during its ownership check is never sent`, async (t) => {
    const h = await harness(t);
    await h.takeover(0);
    assert.equal((await h.call("/health")).status, 200);
    const sent = await h.send(route, route.body, { "fixture-slow-ownership": "1" });
    assert.equal(sent.status, 504);
    assert.equal(JSON.parse(sent.text).error.code, "upstream_timeout");
    assert.ok(sent.ms < DEADLINE_MS, `the check answered, not the Worker's timer after ${sent.ms} ms`);
    assert.equal(h.seen.filter((one) => one.path === route.path).length, 0, "no receiver call");
    const { lines } = await h.state();
    assert.ok(lines.some((line) => line.includes("deadline_expired") && line.includes(sent.id)));
    assertAnswered(route, await h.send(route));
    assert.equal((await h.state()).built, 1);
  });

  test(`workerd: ownership still fences ${route.name}`, async (t) => {
    const h = await harness(t);
    const refused = await h.send(route);
    assert.equal(refused.status, 503);
    assert.equal(JSON.parse(refused.text).error.code, "unavailable");
    assert.deepEqual(h.seen, [], "a deployment that owns nothing contacts no container");

    await h.takeover(0);
    assert.equal((await h.call("/health")).status, 200);
    h.stalls.set(route.path, "fetch");
    const stalled = h.send(route);
    await h.reached(route.path, 1, stalled);
    const change = await h.takeover(7);
    assert.equal(change.status, 409, "a stale epoch is still refused");
    assert.ok(change.ms > DEADLINE_MS / 2, "the change waited for the call in flight");
    assertTimedOut(await stalled);
    assert.equal((await h.state()).built, 1);
  });
}
