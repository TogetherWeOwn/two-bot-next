import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { setImmediate } from "node:timers/promises";
import { TwoBotContainer, type Env } from "../src/index.ts";
import { OWNER_KEY, DEPLOYMENT_HEADER } from "../src/ownership.ts";
import { isRequestId } from "../src/request-id.ts";
import {
  ACTIONS_PATH,
  FORWARDING_DEADLINE_HEADER,
  FORWARDING_TIMEOUT_HEADER,
  MAX_RESPONSE_BYTES as ACTIONS_MAX_RESPONSE_BYTES,
  RECEIVER_PORT,
  REQUEST_TIMEOUT_MS as ACTIONS_REQUEST_TIMEOUT_MS,
  resetIngressLimits,
} from "../src/internal-actions.ts";
import {
  EVENTSUB_PATH,
  EVENTSUB_RECEIVER_PORT,
  MAX_RESPONSE_BYTES as EVENTSUB_MAX_RESPONSE_BYTES,
  REQUEST_TIMEOUT_MS as EVENTSUB_REQUEST_TIMEOUT_MS,
  resetEventsubIngressLimits,
} from "../src/eventsub.ts";

const ID = "deployment-A";
const OWNER = {
  deploymentId: ID, epoch: 1, phase: "active", actor: "fixture-operator",
  timestamp: "2026-10-03T00:00:00.000Z", oldEpoch: 0, oldDeploymentId: null,
};
const SENT_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const SETTLE_BUDGET_MS = 800;
const SENTINEL = "synthetic-prefix-must-never-leave";
const KEYS = `web-staging:${randomBytes(32).toString("hex")}`;

const ENABLED_ENV = {
  CF_VERSION_METADATA: { id: ID },
  DISCORD_TOKEN: "synthetic-discord-token",
  DATABASE_URL: "synthetic-database-value",
  GUILD_ID: "111222333444555666",
  KEEPALIVE_SECONDS: "60",
  REDIRECT_FALLBACK_CODE: "",
  REDIRECT_MAPPINGS_JSON: "[]",
  INTERNAL_ACTIONS_INGRESS: "1",
  TWO_INTERNAL_ACTIONS: "1",
  TWO_INTERNAL_CALLERS: "web-staging:website-staging",
  TWO_INTERNAL_CHANNEL_KEYS: "smoke-throwaway:222333444555666777",
  TWO_INTERNAL_KEYS: KEYS,
  EVENTSUB_INGRESS: "1",
  TWO_EVENTSUB: "1",
  TWO_TWITCH_WEBHOOK_SECRET: ["synthetic", "operator", "secret", "01"].join("-"),
};

const ACTIONS_BODY = '{"action":"announcement.post","channel":"smoke-throwaway"}';
const ACTIONS_HEADERS: Record<string, string> = {
  "content-type": "application/json",
  "x-two-key-id": "web-staging",
  "x-two-timestamp": "1790000000",
  "x-two-nonce": "synthetic-nonce-0001",
  "x-two-signature": `sha256=${"a".repeat(64)}`,
};
const EVENTSUB_BODY = '{"subscription":{"type":"stream.online","version":"1"},"event":{}}';
const EVENTSUB_HEADERS: Record<string, string> = {
  "content-type": "application/json",
  "twitch-eventsub-message-id": "synthetic-delivery-0001",
  "twitch-eventsub-message-timestamp": "2026-10-13T00:00:00.000Z",
  "twitch-eventsub-message-signature": `sha256=${"b".repeat(64)}`,
  "twitch-eventsub-message-type": "notification",
};
const CHALLENGE = "synthetic-challenge-0001";

interface Route {
  label: string;
  path: string;
  port: number;
  timeoutMs: number;
  maxResponseBytes: number;
  request: () => Request;
  validUpstream: () => Response;
}

function directRequest(path: string, headers: Record<string, string>, body: string): Request {
  return new Request(`https://worker.invalid${path}`, {
    method: "POST",
    body,
    headers: { ...headers, [DEPLOYMENT_HEADER]: ID, "x-request-id": SENT_ID },
  });
}

const ROUTES: Route[] = [
  {
    label: "internal-actions",
    path: ACTIONS_PATH,
    port: RECEIVER_PORT,
    timeoutMs: ACTIONS_REQUEST_TIMEOUT_MS,
    maxResponseBytes: ACTIONS_MAX_RESPONSE_BYTES,
    request: () => directRequest(ACTIONS_PATH, ACTIONS_HEADERS, ACTIONS_BODY),
    validUpstream: () => Response.json({ ok: true, request_id: SENT_ID, result: { message_id: "1" } }),
  },
  {
    label: "eventsub",
    path: EVENTSUB_PATH,
    port: EVENTSUB_RECEIVER_PORT,
    timeoutMs: EVENTSUB_REQUEST_TIMEOUT_MS,
    maxResponseBytes: EVENTSUB_MAX_RESPONSE_BYTES,
    request: () => directRequest(EVENTSUB_PATH, EVENTSUB_HEADERS, EVENTSUB_BODY),
    validUpstream: () => Response.json({ ok: true, request_id: SENT_ID }),
  },
];

async function harness(t: TestContext) {
  const database = new DatabaseSync(":memory:");
  t.after(() => database.close());
  t.after(() => { resetIngressLimits(); resetEventsubIngressLimits(); });
  resetIngressLimits();
  resetEventsubIngressLimits();
  const logs: string[] = [];
  for (const method of ["log", "warn", "error"] as const) {
    t.mock.method(console, method, (...args: unknown[]) => { logs.push(args.map(String).join(" ")); });
  }
  const values = new Map<string, unknown>([[OWNER_KEY, OWNER]]);
  const gates: Promise<unknown>[] = [];
  const runtime = {
    running: false,
    async destroy() { this.running = false; },
    start() { this.running = true; },
    monitor: () => new Promise<void>(() => {}),
    getTcpPort: () => ({
      async fetch() { throw new Error("fixture TCP must not be reached: containerFetch is mocked"); },
    }),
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
  const bot = new TwoBotContainer(ctx as unknown as DurableObjectState<{}>, { ...ENABLED_ENV } as unknown as Env);
  await Promise.all(gates);
  runtime.running = true;
  return { bot, runtime, logs };
}

/** The signal gets what is left of the budget once the gate opens, a few milliseconds less than all of it. */
function isBudget(ms: number, timeoutMs: number): boolean {
  return ms > timeoutMs - 1_000 && ms <= timeoutMs;
}

function shrinkDeadline(t: TestContext, timeoutMs: number) {
  const realTimeout = AbortSignal.timeout;
  return t.mock.method(AbortSignal, "timeout", (ms: number) => realTimeout(isBudget(ms, timeoutMs) ? 30 : ms));
}

function assertExistingBudget(timeout: ReturnType<typeof shrinkDeadline>, route: Route): void {
  const asked = timeout.mock.calls.map((call) => call.arguments[0] as number);
  assert.ok(asked.some((ms) => isBudget(ms, route.timeoutMs)),
    `${route.label} must request the existing ${route.timeoutMs}ms receiver deadline (asked: ${asked.join(",")})`);
  assert.ok(asked.every((ms) => ms <= route.timeoutMs),
    `${route.label} must not create a larger budget (asked: ${asked.join(",")})`);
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

function stalledStream(prefix: string | undefined, onCancel?: () => void) {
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

function oversizeCancelStallStream(bytes: number, onCancel: () => void) {
  let delivered = false;
  return new ReadableStream<Uint8Array>({
    pull(controller) {
      if (!delivered) {
        delivered = true;
        controller.enqueue(new Uint8Array(bytes).fill(0x7a));
        return;
      }
      return new Promise<void>(() => {});
    },
    cancel() {
      onCancel();
      return new Promise<void>(() => {});
    },
  }, { highWaterMark: 0 });
}

function jsonResponse(stream: ReadableStream<Uint8Array>, status = 200): Response {
  return new Response(stream, { status, headers: { "content-type": "application/json" } });
}

interface FetchCall { port: unknown; signal: AbortSignal | undefined; pathname: string }

function stubFetch(t: TestContext, bot: TwoBotContainer, impl: (call: FetchCall) => Promise<Response>) {
  const calls: FetchCall[] = [];
  t.mock.method(bot, "containerFetch", (input: unknown, port?: unknown) => {
    const call: FetchCall = {
      port,
      signal: input instanceof Request ? input.signal : undefined,
      pathname: new URL(typeof input === "string" ? input : (input as Request).url).pathname,
    };
    calls.push(call);
    return impl(call);
  });
  return calls;
}

async function assertFixedRefusal(response: Response, label: string): Promise<void> {
  assert.equal(response.status, 503, label);
  assert.equal(response.headers.get("cache-control"), "no-store", label);
  const text = await response.text();
  assert.ok(!text.includes(SENTINEL), `${label}: stalled/late prefix must never leave`);
  assert.ok(!text.includes(KEYS), `${label}: no upstream text may leave`);
  const body = JSON.parse(text) as { ok: boolean; request_id: string; error: Record<string, unknown> };
  assert.equal(body.ok, false);
  assert.equal(body.request_id, SENT_ID, `${label}: honored request id joins the refusal`);
  assert.ok(isRequestId(body.request_id));
  assert.deepEqual(body.error, { code: "unavailable", message: "request refused", retryable: true });
}

const NEVER_FETCH = () => new Promise<Response>(() => {});

for (const route of ROUTES) {
  test(`${route.label}: direct DO handler settles 503 at the existing deadline when fetch ignores abort and never resolves`, async (t) => {
    const h = await harness(t);
    const timeout = shrinkDeadline(t, route.timeoutMs);
    const calls = stubFetch(t, h.bot, NEVER_FETCH);
    const response = await settleWithin(h.bot.fetch(route.request()), `${route.label} never-fetch`);
    await assertFixedRefusal(response, route.label);
    assert.equal(calls.length, 1, "exactly one container fetch: never retry a signed action");
    assert.equal(calls[0]?.port, route.port, "fixed receiver port");
    assert.equal(calls[0]?.pathname, route.path);
    assert.ok(calls[0]?.signal?.aborted, "the existing deadline signal fired");
    assertExistingBudget(timeout, route);
  });

  test(`${route.label}: sub-cap stalled body (cancel also stalls) settles 503 at the deadline, prefix never relayed`, async (t) => {
    const h = await harness(t);
    shrinkDeadline(t, route.timeoutMs);
    let cancelled = 0;
    const calls = stubFetch(t, h.bot, async () =>
      jsonResponse(stalledStream(`{"ok":true,"pad":"${SENTINEL}`, () => { cancelled++; })));
    const response = await settleWithin(h.bot.fetch(route.request()), `${route.label} stalled-body`);
    await assertFixedRefusal(response, route.label);
    await setImmediate();
    assert.ok(cancelled >= 1, "stalled body cleanup is attempted best-effort, never awaited");
    assert.equal(calls.length, 1, "exactly one container fetch: never retry a signed action");
    assert.ok(calls[0]?.signal?.aborted, "the existing deadline signal fired");
  });

  test(`${route.label}: rejected shape with a never-resolving cancel settles 503 promptly`, async (t) => {
    const h = await harness(t);
    let cancelled = 0;
    const calls = stubFetch(t, h.bot, async () => new Response(
      cancelStallStream(() => { cancelled++; }),
      { status: 500, headers: { "content-type": "text/plain" } }));
    const response = await settleWithin(h.bot.fetch(route.request()), `${route.label} rejected-cancel-stall`);
    await assertFixedRefusal(response, route.label);
    assert.ok(cancelled >= 1, "rejected body cleanup attempted without being awaited");
    assert.equal(calls.length, 1);
  });

  test(`${route.label}: oversize body with a never-resolving cancel settles 503 promptly`, async (t) => {
    const h = await harness(t);
    let cancelled = 0;
    const calls = stubFetch(t, h.bot, async () =>
      jsonResponse(oversizeCancelStallStream(route.maxResponseBytes + 1, () => { cancelled++; })));
    const response = await settleWithin(h.bot.fetch(route.request()), `${route.label} oversize-cancel-stall`);
    await assertFixedRefusal(response, route.label);
    assert.ok(cancelled >= 1, "oversize cleanup attempted without being awaited");
    assert.equal(calls.length, 1);
  });

  test(`${route.label}: late valid response is discarded and released; caller already settled 503`, async (t) => {
    const h = await harness(t);
    shrinkDeadline(t, route.timeoutMs);
    let cancelled = 0;
    let release: (() => void) | undefined;
    const calls = stubFetch(t, h.bot, () => new Promise<Response>((resolve) => {
      release = () => resolve(jsonResponse(cancelStallStream(() => { cancelled++; })));
    }));
    const response = await settleWithin(h.bot.fetch(route.request()), `${route.label} late-response`);
    await assertFixedRefusal(response, route.label);
    release!();
    await setImmediate();
    await setImmediate();
    assert.ok(cancelled >= 1, "late response body is released best-effort, never relayed");
    assert.equal(calls.length, 1, "exactly one container fetch: never retry a signed action");
  });

  test(`${route.label}: a request whose gate opens after its deadline is refused, never sent late`, async (t) => {
    const h = await harness(t);
    const calls = stubFetch(t, h.bot, async () => route.validUpstream());
    const { ctx } = h.bot as unknown as { ctx: { blockConcurrencyWhile<T>(run: () => Promise<T>): Promise<T> } };
    const open = ctx.blockConcurrencyWhile;
    const now = Date.now;
    t.mock.method(ctx, "blockConcurrencyWhile", (run: () => Promise<unknown>) => {
      t.mock.method(Date, "now", () => now() + route.timeoutMs);
      return open(run);
    });
    const late = await h.bot.fetch(route.request());
    assert.ok(late.headers.has(FORWARDING_TIMEOUT_HEADER), "the Worker is told this is the deadline");
    await assertFixedRefusal(late, route.label);
    assert.equal(calls.length, 0, "the caller already has its timeout");
    assert.ok(h.logs.some((line) => line.includes("deadline_expired") && line.includes(SENT_ID)));
  });

  test(`${route.label}: the caller's deadline bounds the budget and an expired one is never sent`, async (t) => {
    const h = await harness(t);
    const asked = t.mock.method(AbortSignal, "timeout", () => new AbortController().signal);
    const calls = stubFetch(t, h.bot, async () => route.validUpstream());
    const send = (left: number) => {
      const request = route.request();
      request.headers.set(FORWARDING_DEADLINE_HEADER, String(Date.now() + left));
      return h.bot.fetch(request);
    };
    const expired = await send(-1);
    assert.ok(expired.headers.has(FORWARDING_TIMEOUT_HEADER));
    await assertFixedRefusal(expired, route.label);
    assert.equal(calls.length, 0);
    assert.equal((await send(6_000)).status, 200);
    assert.equal((await send(route.timeoutMs * 2)).status, 200);
    const [partial, capped] = asked.mock.calls.map((call) => (call.arguments as unknown[])[0] as number);
    assert.ok(isBudget(partial!, 6_000), `six seconds were left, not ${partial}`);
    assert.ok(isBudget(capped!, route.timeoutMs), `never more than the budget: ${capped}`);
  });

  test(`${route.label}: a receiver that fails before the deadline is not reported as a timeout`, async (t) => {
    const h = await harness(t);
    stubFetch(t, h.bot, async () => { throw new Error("synthetic connection failure"); });
    const failed = await h.bot.fetch(route.request());
    assert.equal(failed.headers.has(FORWARDING_TIMEOUT_HEADER), false);
    await assertFixedRefusal(failed, route.label);
  });

  test(`${route.label}: after a stalled relay settles, the next direct request on the same DO relays normally`, async (t) => {
    const h = await harness(t);
    shrinkDeadline(t, route.timeoutMs);
    let upstream: () => Promise<Response> = async () =>
      jsonResponse(stalledStream(`{"ok":true,"pad":"${SENTINEL}`));
    const calls = stubFetch(t, h.bot, () => upstream());
    const stalled = await settleWithin(h.bot.fetch(route.request()), `${route.label} stall-then-work (stall)`);
    await assertFixedRefusal(stalled, route.label);
    upstream = async () => route.validUpstream();
    const next = await settleWithin(h.bot.fetch(route.request()), `${route.label} stall-then-work (next)`);
    assert.equal(next.status, 200, "following wrapper work is not held by the settled stall");
    assert.equal((await next.json() as { ok: boolean }).ok, true);
    assert.equal(calls.length, 2, "one fetch per request, no retry of the stalled one");
  });

  test(`${route.label} (preserved): fetch that rejects on abort settles 503 with the fixed envelope`, async (t) => {
    const h = await harness(t);
    shrinkDeadline(t, route.timeoutMs);
    const calls = stubFetch(t, h.bot, (call) => new Promise<Response>((_, reject) => {
      call.signal?.addEventListener("abort",
        () => reject(new DOMException("synthetic abort", "AbortError")), { once: true });
    }));
    const response = await settleWithin(h.bot.fetch(route.request()), `${route.label} abort-rejecting fetch`);
    await assertFixedRefusal(response, route.label);
    assert.equal(calls.length, 1);
  });

  test(`${route.label} (preserved): valid exactly-at-cap response is admitted`, async (t) => {
    const h = await harness(t);
    let payload = new Uint8Array(route.maxResponseBytes);
    for (let i = 0; i < payload.byteLength; i++) payload[i] = (i * 31 + 7) & 0xff;
    if (route.label === "eventsub") {
      payload = new TextEncoder().encode(JSON.stringify({ ok: true, request_id: SENT_ID }).padEnd(route.maxResponseBytes, " "));
    } else {
      payload = new TextEncoder().encode(JSON.stringify({ ok: true, request_id: SENT_ID, result: { message_id: "1" } }).padEnd(route.maxResponseBytes, " "));
    }
    assert.equal(payload.byteLength, route.maxResponseBytes, "fixture reaches the input byte cap");
    stubFetch(t, h.bot, async () => new Response(payload, {
      status: 200, headers: { "content-type": "application/json" },
    }));
    const response = await settleWithin(h.bot.fetch(route.request()), `${route.label} exact-cap`);
    assert.equal(response.status, 200);
    const body = new Uint8Array(await response.arrayBuffer());
    if (route.label === "eventsub") {
      assert.deepEqual(JSON.parse(new TextDecoder().decode(body)), { ok: true, request_id: SENT_ID });
    } else {
      assert.deepEqual(JSON.parse(new TextDecoder().decode(body)), { ok: true, request_id: SENT_ID, result: { message_id: "1" } });
    }
  });

  test(`${route.label} (preserved): small valid response relays with status preserved`, async (t) => {
    const h = await harness(t);
    const calls = stubFetch(t, h.bot, async () => route.validUpstream());
    const response = await settleWithin(h.bot.fetch(route.request()), `${route.label} small-valid`);
    assert.equal(response.status, 200);
    assert.equal(response.headers.get("cache-control"), "no-store");
    assert.equal((await response.json() as { ok: boolean }).ok, true);
    assert.equal(calls.length, 1);
    assert.equal(calls[0]?.port, route.port);
  });

  test(`${route.label} (preserved): cold container refuses 503 without any container fetch`, async (t) => {
    const h = await harness(t);
    h.runtime.running = false;
    const calls = stubFetch(t, h.bot, async () => route.validUpstream());
    const response = await settleWithin(h.bot.fetch(route.request()), `${route.label} cold`);
    await assertFixedRefusal(response, route.label);
    assert.equal(calls.length, 0, "public ingress never contacts a cold container");
  });

  test(`${route.label} (preserved): stale deployment fence refuses 503 without any container fetch`, async (t) => {
    const h = await harness(t);
    const calls = stubFetch(t, h.bot, async () => route.validUpstream());
    const request = route.request();
    request.headers.set(DEPLOYMENT_HEADER, "deployment-B");
    const response = await settleWithin(h.bot.fetch(request), `${route.label} fenced`);
    assert.equal(response.status, 503);
    const body = await response.json() as { error: { code?: string } | string };
    assert.ok(
      (typeof body.error === "object" && body.error.code === "unavailable") || body.error === "ownership_fenced",
      "fence refusal stays a fixed payload-safe 503",
    );
    assert.equal(calls.length, 0, "fenced calls never reach the container");
  });
}

test("internal-actions (preserved): relayed 401 keeps idempotent-replay/retry-after and drops secret headers", async (t) => {
  const h = await harness(t);
  stubFetch(t, h.bot, async () => new Response(
    JSON.stringify({ ok: false, request_id: SENT_ID, error: { code: "unauthorized", message: "unauthorized", retryable: false } }),
    {
      status: 401,
      headers: {
        "content-type": "application/json",
        "idempotent-replay": "true",
        "retry-after": "7",
        "set-cookie": "session=leak",
        "x-secret": "leak",
        "cache-control": "public, max-age=999",
      },
    }));
  const route = ROUTES[0]!;
  const response = await settleWithin(h.bot.fetch(route.request()), "internal-actions header vocabulary");
  assert.equal(response.status, 401);
  assert.equal(response.headers.get("idempotent-replay"), "true");
  assert.equal(response.headers.get("retry-after"), "7");
  assert.equal(response.headers.get("cache-control"), "no-store");
  assert.equal(response.headers.get("set-cookie"), null);
  assert.equal(response.headers.get("x-secret"), null);
  assert.equal((await response.json() as { ok: boolean }).ok, false);
});

test("eventsub (preserved): challenge relays byte for byte, including exactly at the challenge cap", async (t) => {
  const h = await harness(t);
  const route = ROUTES[1]!;
  stubFetch(t, h.bot, async () => new Response(CHALLENGE, {
    status: 200, headers: { "content-type": "text/plain" },
  }));
  const short = await settleWithin(h.bot.fetch(route.request()), "eventsub challenge");
  assert.equal(short.status, 200);
  assert.equal(await short.text(), CHALLENGE, "challenge bytes exact");

  const h2 = await harness(t);
  const atCap = "c".repeat(256);
  stubFetch(t, h2.bot, async () => new Response(atCap, {
    status: 200, headers: { "content-type": "text/plain" },
  }));
  const capped = await settleWithin(h2.bot.fetch(route.request()), "eventsub challenge at cap");
  assert.equal(capped.status, 200);
  const body = await capped.text();
  assert.equal(body.length, 256);
  assert.equal(body, atCap, "challenge bytes exact at the cap");
});

test("eventsub: stalled challenge body settles 503 at the deadline, challenge prefix never relayed", async (t) => {
  const h = await harness(t);
  const route = ROUTES[1]!;
  shrinkDeadline(t, route.timeoutMs);
  let cancelled = 0;
  const calls = stubFetch(t, h.bot, async () => new Response(
    stalledStream(SENTINEL, () => { cancelled++; }),
    { status: 200, headers: { "content-type": "text/plain" } }));
  const response = await settleWithin(h.bot.fetch(route.request()), "eventsub stalled challenge");
  await assertFixedRefusal(response, "eventsub stalled challenge");
  await setImmediate();
  assert.ok(cancelled >= 1, "stalled challenge cleanup attempted best-effort");
  assert.equal(calls.length, 1);
});
