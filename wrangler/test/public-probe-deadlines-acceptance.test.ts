import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { setImmediate } from "node:timers/promises";
import worker, { TwoBotContainer, type Env } from "../src/index.ts";
import { OWNER_KEY, DEPLOYMENT_HEADER } from "../src/ownership.ts";

const ID = "deployment-A";
const CONTROL_TOKEN = "synthetic-control-token-not-a-secret-12345";
const ACTIVE_OWNER = {
  deploymentId: ID, epoch: 1, phase: "active", actor: "fixture-operator",
  timestamp: "2026-10-01T00:00:00.000Z", oldEpoch: 0, oldDeploymentId: null,
};
const WORKER_ENV = {
  CF_VERSION_METADATA: { id: ID },
  OWNERSHIP_CONTROL_TOKEN: CONTROL_TOKEN,
  DISCORD_TOKEN: "synthetic-discord-token",
  DATABASE_URL: "synthetic-database-value",
  GUILD_ID: "111222333444555666",
  KEEPALIVE_SECONDS: "60",
  UNREADY_ALERT_FAILURES: "10",
};
const SETTLE_BUDGET_MS = 800;
const SENTINEL = "synthetic-upstream-sentinel-must-not-leak";
const FIXED_REFUSAL = { ready: false, error_class: "container_unavailable" };
const PROBE_PATHS = ["/health", "/readyz"] as const;

function probeRequest(input: string, init?: RequestInit): Request {
  const req = new Request(input, init);
  req.headers.set(DEPLOYMENT_HEADER, ID);
  return req;
}

async function harness(t: TestContext) {
  const database = new DatabaseSync(":memory:");
  t.after(() => database.close());
  const logs: string[] = [];
  for (const method of ["log", "warn", "error"] as const) {
    t.mock.method(console, method, (...args: unknown[]) => {
      logs.push(args.map(String).join(" "));
    });
  }
  const values = new Map<string, unknown>([[OWNER_KEY, ACTIVE_OWNER]]);
  const gates: Promise<unknown>[] = [];
  const port = {
    async fetch(_request: Request | string): Promise<Response> { return new Response(null); },
  };
  const runtime = {
    running: false,
    async destroy() { this.running = false; },
    start() { this.running = true; },
    monitor: () => new Promise<void>(() => {}),
    getTcpPort: () => port,
  };
  const ctx = {
    exports: { ContainerProxy: () => ({ fetch: () => { throw new Error("unexpected outbound request"); } }) },
    id: { toString: () => "synthetic-do-id" },
    container: runtime,
    storage: {
      get: async (key: string) => values.get(key),
      put: async (key: string | Record<string, unknown>, value?: unknown) => {
        if (typeof key === "string") values.set(key, value);
        else for (const [k, v] of Object.entries(key)) values.set(k, v);
      },
      delete: async (key: string) => values.delete(key),
      kv: {
        get: (key: string) => values.get(key),
        put: (key: string, value: unknown) => { values.set(key, value); },
        delete: (key: string) => values.delete(key),
      },
      sql: {
        exec(query: string, ...bindings: (string | number | null)[]) {
          return database.prepare(query).all(...bindings);
        },
      },
      setAlarm: async () => {},
      deleteAlarm: async () => {},
      sync: async () => {},
    },
    blockConcurrencyWhile<T>(callback: () => Promise<T>) {
      const promise = callback();
      gates.push(promise);
      return promise;
    },
  };
  const bot = new TwoBotContainer(
    ctx as unknown as DurableObjectState<{}>,
    { CF_VERSION_METADATA: { id: ID }, OWNERSHIP_CONTROL_TOKEN: CONTROL_TOKEN, ...WORKER_ENV } as Env,
  );
  await Promise.all(gates);
  await bot.startAndWaitForPorts();
  return { bot, logs, values, ctx, database, port };
}

function shrinkDeadline(t: TestContext) {
  const realTimeout = AbortSignal.timeout;
  return t.mock.method(AbortSignal, "timeout", (ms: number) => realTimeout(ms === 6000 ? 30 : ms));
}

async function settleWithin<T>(work: Promise<T>, label: string, ms = SETTLE_BUDGET_MS): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const guard = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${label} did not settle within ${ms}ms of a 30ms deadline`)), ms);
  });
  try {
    return await Promise.race([work, guard]);
  } finally {
    clearTimeout(timer);
  }
}

function stalledStream(prefix?: string, onCancel?: () => void) {
  let pulled = false;
  return new ReadableStream<Uint8Array>({
    pull(controller) {
      if (prefix !== undefined && !pulled) {
        pulled = true;
        controller.enqueue(new TextEncoder().encode(prefix));
        return;
      }
      return new Promise<void>(() => {});
    },
    cancel() {
      onCancel?.();
      return new Promise<void>(() => {});
    },
  }, { highWaterMark: 0 });
}

function cancelStallStream(onCancel: () => void) {
  return new ReadableStream<Uint8Array>({
    pull() {},
    cancel() {
      onCancel();
      return new Promise<void>(() => {});
    },
  }, { highWaterMark: 0 });
}

const NEVER_FETCH = () => new Promise<Response>(() => {});

function assertNoSentinel(body: string, logs: string[]) {
  assert.ok(!body.includes(SENTINEL), "fixed refusal must not carry upstream bytes");
  assert.ok(logs.every((line) => !line.includes(SENTINEL)), "logs must not carry upstream bytes");
}

for (const path of PROBE_PATHS) {
  test(`DO ${path}: fetch that ignores abort and never resolves settles as the fixed refusal at the deadline`, async (t) => {
    const h = await harness(t);
    const timeout = shrinkDeadline(t);
    let seenSignal: AbortSignal | undefined;
    t.mock.method(h.port, "fetch", (request: Request) => {
      seenSignal = request.signal;
      return NEVER_FETCH();
    });
    const response = await settleWithin(
      h.bot.fetch(probeRequest(`https://worker.invalid${path}`)), `DO ${path} never-fetch`);
    assert.equal(response.status, 500);
    assert.deepEqual(await response.json(), FIXED_REFUSAL);
    assert.ok(seenSignal?.aborted, "the deadline signal fired");
    assert.ok(timeout.mock.calls.some((call) => call.arguments[0] === 6000),
      `${path} must request the 6 s deadline`);
  });

  test(`DO ${path}: rejected sub-cap stalled body settles as the fixed refusal at the deadline`, async (t) => {
    const h = await harness(t);
    shrinkDeadline(t);
    let cancelled = 0;
    t.mock.method(h.port, "fetch", async () => new Response(
      stalledStream(SENTINEL, () => { cancelled++; }),
      { status: 503, headers: { "content-type": "text/plain" } }));
    const response = await settleWithin(
      h.bot.fetch(probeRequest(`https://worker.invalid${path}`)), `DO ${path} rejected-stalled-body`);
    assert.equal(response.status, 500);
    const body = await response.text();
    assert.deepEqual(JSON.parse(body), FIXED_REFUSAL);
    assertNoSentinel(body, h.logs);
    assert.ok(cancelled >= 1, "stalled rejected body cleanup is attempted");
  });

  test(`DO ${path}: abort-shaped response whose body then stalls still settles as the fixed refusal`, async (t) => {
    const h = await harness(t);
    shrinkDeadline(t);
    let cancelled = 0;
    t.mock.method(h.port, "fetch", (request: Request) =>
      new Promise<Response>((resolve) => {
        request.signal.addEventListener("abort", () => resolve(new Response(
          stalledStream(`Error proxying request to container: ${SENTINEL}`, () => { cancelled++; }),
          { status: 500, headers: { "content-type": "text/plain" } })), { once: true });
      }));
    const response = await settleWithin(
      h.bot.fetch(probeRequest(`https://worker.invalid${path}`)), `DO ${path} abort-shaped-stalled-body`);
    assert.equal(response.status, 500);
    const body = await response.text();
    assert.deepEqual(JSON.parse(body), FIXED_REFUSAL);
    assertNoSentinel(body, h.logs);
    await setImmediate();
    assert.ok(cancelled >= 1, "abort-shaped body cleanup is attempted");
  });

  test(`DO ${path}: late response after the deadline is discarded and cannot replace the fixed refusal`, async (t) => {
    const h = await harness(t);
    shrinkDeadline(t);
    let cancelled = 0;
    let release: (() => void) | undefined;
    t.mock.method(h.port, "fetch", () => new Promise<Response>((resolve) => {
      release = () => resolve(new Response(
        cancelStallStream(() => { cancelled++; }),
        { status: 200, headers: { "content-type": "application/json" } }));
    }));
    const response = await settleWithin(
      h.bot.fetch(probeRequest(`https://worker.invalid${path}`)), `DO ${path} late-response`);
    assert.equal(response.status, 500);
    const body = await response.text();
    assert.deepEqual(JSON.parse(body), FIXED_REFUSAL);
    release!();
    await setImmediate();
    await setImmediate();
    assert.ok(cancelled >= 1, "late response body is released best-effort");
    assertNoSentinel(body, h.logs);
  });
}

let outerIpCounter = 100;
function outerHarness(t: TestContext, upstream: () => Promise<Response>) {
  const logs: string[] = [];
  for (const method of ["log", "warn", "error"] as const) {
    t.mock.method(console, method, (...args: unknown[]) => {
      logs.push(args.map(String).join(" "));
    });
  }
  const forwarded: Request[] = [];
  const env = {
    REDIRECT_MAPPINGS_JSON: "[]",
    REDIRECT_FALLBACK_CODE: "fallbackCode",
    CF_VERSION_METADATA: { id: ID },
    TWO_BOT: {
      getByName: () => ({
        fetch: async (r: Request) => {
          forwarded.push(r);
          return upstream();
        },
      }),
    },
  } as unknown as Env;
  const ctx = { waitUntil() {} } as unknown as ExecutionContext;
  const ip = `192.0.2.${outerIpCounter++}`;
  const fetchProbe = (path: string, init?: RequestInit) =>
    worker.fetch(
      new Request(`https://worker.invalid${path}`, {
        ...init,
        headers: { "cf-connecting-ip": ip, ...(init?.headers ?? {}) },
      }),
      env,
      ctx,
    );
  return { env, ctx, logs, forwarded, fetchProbe };
}

for (const path of PROBE_PATHS) {
  test(`Worker ${path}: rejected DO response whose cancel never resolves still settles as the fixed refusal`, async (t) => {
    shrinkDeadline(t);
    let cancelled = 0;
    const h = outerHarness(t, async () => new Response(
      stalledStream(SENTINEL, () => { cancelled++; }),
      { status: 500, headers: { "content-type": "text/plain" } }));
    const response = await settleWithin(h.fetchProbe(path), `Worker ${path} rejected-cancel-stall`);
    assert.equal(response.status, 500);
    const body = await response.text();
    assert.deepEqual(JSON.parse(body), FIXED_REFUSAL);
    assertNoSentinel(body, h.logs);
    assert.ok(cancelled >= 1, "rejected body cleanup attempted without being awaited");
  });
}

test("Worker /readyz end-to-end: rejected sub-cap stalled container body settles as the fixed refusal with the serving version", async (t) => {
  const h = await harness(t);
  shrinkDeadline(t);
  let cancelled = 0;
  t.mock.method(h.port, "fetch", async () => new Response(
    stalledStream(SENTINEL, () => { cancelled++; }),
    { status: 503, headers: { "content-type": "text/plain" } }));
  const env = {
    CF_VERSION_METADATA: { id: ID },
    TWO_BOT: { getByName: () => h.bot },
  } as unknown as Env;
  const response = await settleWithin(
    worker.fetch(
      new Request("https://worker.invalid/readyz", { headers: { "cf-connecting-ip": "192.0.2.200" } }),
      env,
      { waitUntil() {} } as unknown as ExecutionContext,
    ),
    "Worker /readyz end-to-end stalled rejected body");
  assert.equal(response.status, 500);
  assert.equal(response.headers.get("x-two-worker-version"), ID);
  const body = await response.text();
  assert.deepEqual(JSON.parse(body), FIXED_REFUSAL);
  assertNoSentinel(body, h.logs);
  assert.ok(cancelled >= 1, "stalled rejected body cleanup is attempted");
});

test("DO probes (preserved): bot 200 and JSON 503 answers forward byte-for-byte", async (t) => {
  const h = await harness(t);
  const healthBody = '{"status":"ok"}\n';
  t.mock.method(h.port, "fetch", async () => new Response(
    healthBody, { status: 200, headers: { "content-type": "application/json" } }));
  const health = await h.bot.fetch(probeRequest("https://worker.invalid/health"));
  assert.equal(health.status, 200);
  assert.equal(await health.text(), healthBody);

  const h2 = await harness(t);
  const readyBody = '{"ready":true}\n';
  t.mock.method(h2.port, "fetch", async () => new Response(
    readyBody, { status: 200, headers: { "content-type": "application/json" } }));
  const ready = await h2.bot.fetch(probeRequest("https://worker.invalid/readyz"));
  assert.equal(ready.status, 200);
  assert.equal(await ready.text(), readyBody);

  const h3 = await harness(t);
  const parkedBody = '{"ready":false}\n';
  t.mock.method(h3.port, "fetch", async () => new Response(
    parkedBody, { status: 503, headers: { "content-type": "application/json" } }));
  const parked = await h3.bot.fetch(probeRequest("https://worker.invalid/readyz"));
  assert.equal(parked.status, 503, "parked readiness must stay 503");
  assert.equal(await parked.text(), parkedBody);
});

test("DO /readyz (preserved): a successful multi-chunk streamed body forwards intact", async (t) => {
  const h = await harness(t);
  const encoder = new TextEncoder();
  const chunks = ['{"ready":true,', '"components":[["process","ready"]]}\n'];
  let index = 0;
  t.mock.method(h.port, "fetch", async () => new Response(new ReadableStream<Uint8Array>({
    pull(controller) {
      if (index < chunks.length) controller.enqueue(encoder.encode(chunks[index++]));
      else controller.close();
    },
  }, { highWaterMark: 0 }), { status: 200, headers: { "content-type": "application/json" } }));
  const response = await settleWithin(
    h.bot.fetch(probeRequest("https://worker.invalid/readyz")), "DO /readyz streamed success");
  assert.equal(response.status, 200);
  assert.equal(await response.text(), chunks.join(""));
});

test("DO probes (preserved): wrong deployment fence refuses before any container fetch", async (t) => {
  const h = await harness(t);
  const upstream = t.mock.method(h.port, "fetch", async () => new Response("unreachable"));
  for (const path of PROBE_PATHS) {
    const req = new Request(`https://worker.invalid${path}`);
    req.headers.set(DEPLOYMENT_HEADER, "deployment-B");
    const response = await h.bot.fetch(req);
    assert.equal(response.status, 503);
    await response.text();
  }
  assert.equal(upstream.mock.callCount(), 0, "fenced probes never reach the container");
});

test("Worker probes (preserved): bot answers forward with serving version, HEAD stays HEAD with the fence stamped", async (t) => {
  const okBody = '{"status":"ok"}\n';
  const ok = outerHarness(t, async () => new Response(
    okBody, { status: 200, headers: { "content-type": "application/json" } }));
  const health = await ok.fetchProbe("/health");
  assert.equal(health.status, 200);
  assert.equal(health.headers.get("x-two-worker-version"), ID);
  assert.equal(await health.text(), okBody);
  assert.equal(ok.forwarded.length, 1);
  assert.equal(ok.forwarded[0]!.headers.get(DEPLOYMENT_HEADER), ID,
    "the outer Worker stamps its own deployment fence");

  const parkedBody = '{"ready":false}\n';
  const parkedHarness = outerHarness(t, async () => new Response(
    parkedBody, { status: 503, headers: { "content-type": "application/json" } }));
  const parked = await parkedHarness.fetchProbe("/readyz");
  assert.equal(parked.status, 503, "parked readiness must stay 503");
  assert.equal(parked.headers.get("x-two-worker-version"), ID);
  assert.equal(await parked.text(), parkedBody);

  const head = outerHarness(t, async () => new Response(null, { status: 200 }));
  const headResponse = await head.fetchProbe("/readyz", { method: "HEAD" });
  assert.equal(headResponse.status, 200);
  assert.equal(await headResponse.text(), "");
  assert.equal(head.forwarded.length, 1);
  assert.equal(head.forwarded[0]!.method, "HEAD", "HEAD forwards as HEAD");
});
