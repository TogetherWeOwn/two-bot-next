import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { setImmediate } from "node:timers/promises";
import { TwoBotContainer, type Env } from "../src/index.ts";
import { OWNER_KEY } from "../src/ownership.ts";
import { type MetricsAlertState } from "../src/alert-rules.ts";
import { type RemediationState } from "../src/remediation.ts";
import { metricsBody } from "./fixtures/metrics.ts";

const ID = "deployment-A";
const LEGACY_WEBHOOK = "https://discord.com/api/webhooks/123456789012345678/synthetic-token-not-a-secret";
const CHANNEL_ID = "123456789012345678";
const ALERT_URL = `https://discord.com/api/v10/channels/${CHANNEL_ID}/messages`;
const SENTINEL = "synthetic-transport-detail-must-not-escape";
const TURN_LIMIT_MS = 30_000;
const ENV = {
  CF_VERSION_METADATA: { id: ID },
  OWNERSHIP_CONTROL_TOKEN: "synthetic-control-token-not-a-secret-12345",
  KEEPALIVE_SECONDS: "60",
  UNREADY_ALERT_FAILURES: "1",
  OPS_ALERT_CHANNEL_ID: CHANNEL_ID,
  DISCORD_TOKEN: "synthetic-discord-alert-token",
  OPS_ALERT_FORWARDING: "on",
};
const FIRING = [
  "job_consecutive_failures:counter",
  "job_consecutive_failures:rank",
  "job_consecutive_failures:settings",
  "voice_creator_map_stale",
];

function burstMetrics() {
  return metricsBody(3)
    .replace('two_bot_job_consecutive_failures{job="counter"} 0', 'two_bot_job_consecutive_failures{job="counter"} 3')
    .replace('two_bot_job_consecutive_failures{job="settings"} 0', 'two_bot_job_consecutive_failures{job="settings"} 3')
    .replace("two_bot_voice_creator_map_generation 0", "two_bot_voice_creator_map_generation 1")
    .replace("two_bot_voice_creator_map_age_seconds 0", "two_bot_voice_creator_map_age_seconds 660");
}

function track<T>(promise: Promise<T>) {
  const state = { settled: false, error: undefined as unknown, endedAt: 0 };
  void promise.then(
    () => { state.settled = true; state.endedAt = Date.now(); },
    (error) => { state.settled = true; state.error = error; state.endedAt = Date.now(); },
  );
  return state;
}

async function flush() {
  for (let i = 0; i < 3; i++) await setImmediate();
}

// Incremental ticks allow continuations to start the next real production timer;
// a single giant tick would accidentally serialize even concurrent transports.
async function advance(t: TestContext, ms: number) {
  await flush();
  for (let left = ms; left > 0;) {
    const step = Math.min(250, left);
    t.mock.timers.tick(step);
    left -= step;
    await flush();
  }
}

type Post = {
  url: string;
  init: RequestInit;
  content: string;
  stored: Map<string, unknown>;
  logs: string[];
  startedAt: number;
  scheduleCalls: number;
  pendingKeepalives: number;
  abortedAt?: number;
};
type Sender = "readiness" | "metrics" | "remediation";
function sender(post: Post): Sender {
  if (post.content.includes(" REMEDIATION ")) return "remediation";
  if (/\b(ALERT|RESOLVED) /.test(post.content)) return "metrics";
  return "readiness";
}

function rejectingBody(status: number) {
  const state = { cancels: 0 };
  const response = new Response(new ReadableStream<Uint8Array>({
    cancel() {
      state.cancels++;
      return Promise.reject(new Error(`${SENTINEL} ${LEGACY_WEBHOOK}`));
    },
  }, { highWaterMark: 0 }), { status });
  return { response, state };
}

async function alertHarness(t: TestContext, options: {
  probeDelay?: number; scheduleDelayMs?: number; env?: Partial<Env>;
} = {}) {
  t.mock.timers.enable({ apis: ["Date", "setTimeout"], now: 1_800_000_000_000 });
  // node's native AbortSignal.timeout does not use mock.timers' clock.
  t.mock.method(AbortSignal, "timeout", (ms: number) => {
    const controller = new AbortController();
    setTimeout(() => controller.abort(new DOMException("deadline", "TimeoutError")), ms);
    return controller.signal;
  });
  const database = new DatabaseSync(":memory:");
  const values = new Map<string, unknown>([[OWNER_KEY, {
    deploymentId: ID, epoch: 1, phase: "active", actor: "fixture-operator",
    timestamp: "2026-10-01T00:00:00.000Z", oldEpoch: 0, oldDeploymentId: null,
  }]]);
  const logs: string[] = [];
  for (const method of ["log", "warn", "error"] as const) {
    t.mock.method(console, method, (...args: unknown[]) => logs.push(args.map(String).join(" ")));
  }
  const gates: ReturnType<typeof track>[] = [];
  const posts: Post[] = [];
  const paths: string[] = [];
  const releases: (() => void)[] = [];
  let stopping = false;
  let failKey: string | undefined;
  let scheduleCalls = () => 0;
  let transport = async (_post: Post): Promise<Response> => new Response(null, { status: 204 });
  const pendingKeepalives = () =>
    database.prepare("SELECT * FROM container_schedules WHERE callback = 'keepalive'").all().length;
  const ctx = {
    exports: { ContainerProxy: () => ({ fetch() { throw new Error("unexpected outbound request"); } }) },
    id: { toString: () => "synthetic-do-id" },
    container: {
      running: false,
      async destroy() { this.running = false; },
      start() { this.running = true; },
      monitor: () => new Promise<void>(() => {}),
      getTcpPort: () => ({ async fetch() { throw new Error("use synthetic containerFetch"); } }),
    },
    storage: {
      get: async (key: string) => structuredClone(values.get(key)),
      put: async (key: string | Record<string, unknown>, value?: unknown) => {
        const entries = typeof key === "string" ? [[key, value] as const] : Object.entries(key);
        for (const [name, item] of entries) {
          if (name === failKey) throw new Error(SENTINEL);
          values.set(name, structuredClone(item));
        }
      },
      delete: async (key: string) => values.delete(key),
      kv: {
        get: (key: string) => values.get(key),
        put: (key: string, value: unknown) => { values.set(key, structuredClone(value)); },
        delete: (key: string) => values.delete(key),
      },
      sql: { exec: (query: string, ...bindings: (string | number | null)[]) => database.prepare(query).all(...bindings) },
      setAlarm: async () => {}, deleteAlarm: async () => {}, sync: async () => {},
    },
    blockConcurrencyWhile<T>(callback: () => Promise<T>) {
      const work = callback();
      gates.push(track(work));
      return work;
    },
  };
  const bot = new TwoBotContainer(ctx as unknown as DurableObjectState<{}>, { ...ENV, ...options.env } as Env);
  await flush();
  t.mock.method(bot, "containerFetch", async (input: string | Request) => {
    const path = new URL(typeof input === "string" ? input : input.url).pathname;
    paths.push(path);
    if (options.probeDelay && !stopping) await new Promise((resolve) => setTimeout(resolve, options.probeDelay));
    return path === "/metrics" ? new Response(burstMetrics()) : new Response(null, { status: 503 });
  });
  t.mock.method(globalThis, "fetch", async (url: string | URL | Request, init: RequestInit) => {
    const post: Post = {
      url: String(url), init, content: JSON.parse(String(init.body)).content,
      stored: structuredClone(values), logs: [...logs],
      startedAt: Date.now(), scheduleCalls: scheduleCalls(), pendingKeepalives: pendingKeepalives(),
    };
    if (init.signal) {
      init.signal.addEventListener("abort", () => { post.abortedAt = Date.now(); }, { once: true });
    }
    posts.push(post);
    return stopping ? new Response(null, { status: 204 }) : transport(post);
  });
  await bot.onStart();
  const scheduleDelayMs = options.scheduleDelayMs ?? 0;
  let delaysLeft = scheduleDelayMs > 0 ? 1 : 0;
  const originalSchedule = bot.schedule.bind(bot);
  const schedules = t.mock.method(bot, "schedule", async (...args: unknown[]) => {
    if (delaysLeft > 0) {
      delaysLeft -= 1;
      await new Promise((resolve) => setTimeout(resolve, scheduleDelayMs));
    }
    return await (originalSchedule as (...inner: unknown[]) => Promise<unknown>)(...args);
  });
  scheduleCalls = () => schedules.mock.callCount();
  const tick = async () => {
    const [pending] = await bot.listSchedules<{ startedAt: number }>("keepalive");
    assert.ok(pending, "a real SDK schedule supplies the callback identity");
    await bot.keepalive(pending.payload!, pending);
  };
  const events = () => logs.filter((line) => line.startsWith("{")).map((line) => JSON.parse(line));
  t.after(async () => {
    stopping = true;
    failKey = undefined;
    for (let i = 0; i < 4; i++) {
      for (const release of releases.splice(0)) release();
      await advance(t, 6_000);
    }
    database.close();
  });
  function deferred<T>(success: T) {
    let resolve!: (value: T) => void;
    let reject!: (error: unknown) => void;
    const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
    releases.push(() => resolve(success));
    return { promise, resolve: () => resolve(success), reject: () => reject(new Error(`${SENTINEL} ${LEGACY_WEBHOOK}`)) };
  }
  function bodyResponse(status = 200) {
    const cancel = deferred<void>(undefined);
    const state = { cancels: 0 };
    const response = new Response(new ReadableStream<Uint8Array>({
      cancel() { state.cancels++; return cancel.promise; },
    }, { highWaterMark: 0 }), { status });
    return { response, state, cancel };
  }
  return {
    bot, values, logs, posts, paths, gates, schedules, tick, events, deferred, bodyResponse,
    setTransport: (next: typeof transport) => { transport = next; },
    failWrite: (key: string) => { failKey = key; },
    pending: () => database.prepare("SELECT * FROM container_schedules WHERE callback = 'keepalive'").all() as unknown[],
  };
}

type Harness = Awaited<ReturnType<typeof alertHarness>>;
function assertCore(h: Harness) {
  assert.deepEqual(h.paths, ["/readyz", "/metrics", "/ops/deletion-reviews"], "optional transport must not skip any observation");
  assert.equal((h.values.get("two-bot:readiness") as { alerted: boolean }).alerted, true);
  assert.deepEqual([...(h.values.get("two-bot:metrics-alerts") as MetricsAlertState).firing].sort(), FIRING);
  assert.equal((h.values.get("two-bot:remediation") as RemediationState).scopes["voice-stall"].phase, "reload-recommended");
  assert.equal(h.events().filter((event) => event.event === "container_unready_alert").length, 1);
  const metricLogs = h.events().filter((event) => event.event === "metrics_alert");
  assert.deepEqual(metricLogs.map((event) => /\bALERT ([^ ]+)/.exec(event.content)?.[1]?.replace(/:$/, "")).sort(), FIRING,
    "every transition keeps its primary log even if some optional POSTs are omitted");
  assert.equal(h.events().filter((event) => event.event === "remediation_recommendation").length, 1);
  assert.equal(h.schedules.mock.callCount(), 1, "one successor insertion, not merely one final row");
  assert.equal(h.pending().length, 1);
  assert.ok(h.gates.every((gate) => gate.settled && gate.error === undefined), "owned gate callbacks have returned");
}

function assertAttempts(h: Harness) {
  assert.equal(new Set(h.posts.map((post) => post.content)).size, h.posts.length, "at most one POST per transition");
  for (const post of h.posts) {
    assert.equal(post.url, ALERT_URL);
    assert.equal(new Headers(post.init.headers).get("authorization"), `Bot ${ENV.DISCORD_TOKEN}`);
    assert.equal(post.init.method, "POST");
    assert.equal(post.init.redirect, "error");
    assert.ok(post.init.signal instanceof AbortSignal);
    assert.deepEqual(JSON.parse(String(post.init.body)).allowed_mentions, { parse: [], replied_user: false });
    assert.doesNotMatch(post.content, /@|<@/);
    const kind = sender(post);
    if (kind === "readiness") {
      assert.equal((post.stored.get("two-bot:readiness") as { alerted: boolean }).alerted, true);
      assert.ok(post.logs.some((line) => line.includes('"event":"container_unready_alert"')));
    } else if (kind === "metrics") {
      const key = /\bALERT ([^ ]+)/.exec(post.content)?.[1]?.replace(/:$/, "");
      assert.ok((post.stored.get("two-bot:metrics-alerts") as MetricsAlertState).firing.includes(key!));
      assert.ok(post.logs.some((line) => line.includes('"event":"metrics_alert"') && line.includes(`ALERT ${key}`)));
    } else {
      assert.equal((post.stored.get("two-bot:remediation") as RemediationState).scopes["voice-stall"].phase, "reload-recommended");
      assert.ok(post.logs.some((line) => line.includes('"event":"remediation_recommendation"')));
    }
    assert.ok(post.scheduleCalls >= 1, "the successor schedule is invoked before this POST");
    assert.equal(post.pendingKeepalives, 1, "the successor keepalive row exists before this POST");
  }
  for (const forbidden of [LEGACY_WEBHOOK, ALERT_URL, SENTINEL, ENV.OWNERSHIP_CONTROL_TOKEN, ENV.DISCORD_TOKEN]) {
    assert.ok(h.logs.every((line) => !line.includes(forbidden)), "fixed diagnostics never expose transport details or bindings");
  }
}

function assertWebhookStatus(h: Harness, target: Sender, status: number) {
  const readiness = h.events().filter((event) => event.event === "container_unready_webhook_failed");
  const metrics = h.events().filter((event) => event.event === "metrics_alert_webhook_failed");
  if (target === "readiness") {
    assert.equal(readiness.length, 1, "readiness delivery failure keeps its own event");
    assert.equal(metrics.length, 0, "a readiness failure is not reported as a metrics webhook failure");
    assert.equal(readiness[0].status, status, "the received HTTP status survives body cancellation");
    assert.equal(readiness[0].notification, "container_unready_alert");
  } else {
    assert.equal(metrics.length, 1, `${target} delivery failure is reported on the metrics webhook event`);
    assert.equal(readiness.length, 0, "a metrics or remediation failure is not reported as readiness");
    assert.equal(metrics[0].status, status, "the received HTTP status survives body cancellation");
    assert.equal(Object.hasOwn(metrics[0], "notification"), false);
  }
}

async function boundedTick(t: TestContext, h: Harness) {
  const startedAt = Date.now();
  const work = track(h.tick());
  await advance(t, TURN_LIMIT_MS);
  assert.equal(work.settled, true, "keepalive settles within the 30-second ownership gate, independently of optional transport");
  assert.equal(work.error, undefined);
  assert.ok(work.endedAt - startedAt <= TURN_LIMIT_MS, "the aggregate turn, including probes, fits the gate");
  return work;
}

test("fast burst: all six notifications deliver once, after persistence and primary logs", async (t) => {
  const h = await alertHarness(t);
  const work = track(h.tick());
  await flush();
  assert.equal(work.settled, true, "fast delivery does not wait out a budget timer");
  assert.equal(work.error, undefined);
  assertCore(h);
  assert.equal(h.posts.length, 6, "fixture really creates readiness + four metrics + remediation");
  assertAttempts(h);
  await h.tick();
  assert.equal(h.posts.length, 6, "no duplicate transition on the next identical observation");
});

test("six 5.5-second replies do not serially multiply the whole-turn allowance", async (t) => {
  const h = await alertHarness(t, { probeDelay: 5_500 });
  h.setTransport(() => new Promise((resolve) => setTimeout(() => resolve(new Response(null, { status: 204 })), 5_500)));
  await boundedTick(t, h);
  assertCore(h);
  assert.ok(h.posts.length > 0 && h.posts.length <= 6, "bounded best effort, not blanket forwarding disablement");
  assertAttempts(h);
  const attempts = h.posts.length;
  await advance(t, 60_000);
  assert.equal(h.posts.length, attempts, "late completions cannot start more transport after the turn");
  const next = track(h.bot.onStart());
  await flush();
  assert.equal(next.settled, true, "unrelated subsequent owned startup/arming can proceed");
  assert.equal(next.error, undefined);
  assert.equal(h.pending().length, 1, "later startup reuses the successor");
  const repeated = track(h.tick());
  await advance(t, TURN_LIMIT_MS);
  assert.equal(repeated.settled, true);
  assert.equal(repeated.error, undefined);
  assert.equal(h.posts.length, attempts, "a consumed allowance is never an outbox replay on the next tick");
});

test("forwarding that starts 20s into the turn is clipped to the remaining 4s", async (t) => {
  const h = await alertHarness(t, { scheduleDelayMs: 20_000 });
  h.setTransport(() => new Promise((resolve) => setTimeout(() => resolve(new Response(null, { status: 204 })), 5_500)));
  const baseline = Date.now();
  const work = track(h.tick());
  await advance(t, 20_000);
  assert.ok(h.posts.length >= 1, "forwarding starts once essential scheduling finishes");
  assert.ok(h.posts.every((post) => post.startedAt - baseline >= 18_000), "transport does not start before the delayed essential step");
  assert.ok(h.posts.every((post) => post.startedAt - baseline === 20_000), "transport starts when the successor schedule returns");
  assert.equal(work.settled, false, "the clipped allowance is still in flight when forwarding starts");
  await advance(t, 4_000);
  assert.equal(work.settled, true, "the clipped turn settles at the 24s cutoff, not the 30s gate");
  assert.equal(work.error, undefined);
  assert.equal(work.endedAt - baseline, 24_000, "settlement is the cutoff, not the slow transport");
  assert.equal(h.posts.length, 1, "the remaining allowance admits one attempt, not the whole burst");
  assert.ok(h.posts.every((post) => post.abortedAt !== undefined && post.abortedAt - baseline === 24_000), "the attempt is aborted at the cutoff");
  assertCore(h);
  assertAttempts(h);
  const attempts = h.posts.length;
  await advance(t, 60_000);
  assert.equal(h.posts.length, attempts, "a late transport completion cannot start another attempt");
  await h.tick();
  assert.equal(h.posts.length, attempts, "a clipped turn is not replayed");
});

test("forwarding does not start once essential work reaches the 24s cutoff", async (t) => {
  const h = await alertHarness(t, { scheduleDelayMs: 24_000 });
  const hung = h.deferred(new Response(null, { status: 204 }));
  h.setTransport(() => hung.promise);
  const baseline = Date.now();
  const work = track(h.tick());
  await advance(t, 24_000);
  assert.equal(work.settled, true, "an exhausted allowance returns without waiting on transport");
  assert.equal(work.error, undefined);
  assert.equal(work.endedAt - baseline, 24_000, "no optional wait is appended at the cutoff");
  assert.equal(h.posts.length, 0, "no optional POST is added once the cutoff is reached");
  assertCore(h);
  await advance(t, 60_000);
  assert.equal(h.posts.length, 0, "nothing is retried after the turn");
  await h.tick();
  assert.equal(h.posts.length, 0, "the next observation does not replay the skipped burst");
});

test("essential work past the 24s cutoff adds no optional wait or POST", async (t) => {
  const h = await alertHarness(t, { scheduleDelayMs: 26_000 });
  const hung = h.deferred(new Response(null, { status: 204 }));
  h.setTransport(() => hung.promise);
  const baseline = Date.now();
  const work = track(h.tick());
  await advance(t, 26_000);
  assert.equal(work.settled, true, "essential scheduling may finish after the cutoff");
  assert.equal(work.error, undefined);
  assert.equal(work.endedAt - baseline, 26_000, "no optional six-second wait is appended");
  assert.equal(h.posts.length, 0, "no optional POST is added after the cutoff");
  assertCore(h);
  await advance(t, 60_000);
  assert.equal(h.posts.length, 0, "nothing is retried after the turn");
  const next = track(h.tick());
  await flush();
  assert.equal(next.settled, true, "the next owned turn is not held by skipped forwarding");
  assert.equal(next.error, undefined);
  assert.equal(h.posts.length, 0, "unchanged observations do not replay a skipped burst");
});

for (const target of ["readiness", "metrics", "remediation"] as const) {
  for (const failure of ["fetch", "cleanup"] as const) {
    test(`${target}: immediate ${failure} rejection preserves essential work and fixed diagnostics`, async (t) => {
      const h = await alertHarness(t);
      let used = false;
      h.setTransport(async (post) => {
        if (used || sender(post) !== target) return new Response(null, { status: 204 });
        used = true;
        if (failure === "fetch") throw new Error(`${SENTINEL} ${LEGACY_WEBHOOK}`);
        return new Response(new ReadableStream({
          cancel() { return Promise.reject(new Error(`${SENTINEL} ${LEGACY_WEBHOOK}`)); },
        }, { highWaterMark: 0 }));
      });
      await boundedTick(t, h);
      assert.equal(used, true);
      assertCore(h);
      assert.equal(h.posts.length, 6, "an immediate refusal leaves time for the other fast notifications");
      assertAttempts(h);
      await h.tick();
      assert.equal(h.posts.length, 6, "failed delivery is not retried");
    });
  }

  for (const status of [200, 500]) {
    test(`${target}: response ${status} with never-settling cancellation cannot hold the turn`, async (t) => {
      const h = await alertHarness(t);
      const body = h.bodyResponse(status);
      let used = false;
      h.setTransport(async (post) => {
        if (!used && sender(post) === target) { used = true; return body.response; }
        return new Response(null, { status: 204 });
      });
      await boundedTick(t, h);
      assert.equal(used, true, "the intended sender reaches the adverse response");
      assert.equal(body.state.cancels, 1, "cleanup is attempted once, best effort");
      assertCore(h);
      assertAttempts(h);
      assertWebhookStatus(h, target, status);
      const count = h.posts.length;
      body.cancel.reject();
      await advance(t, 60_000);
      assert.equal(h.posts.length, count, "late cleanup rejection cannot retry or resume forwarding");
      assertAttempts(h);
      assertWebhookStatus(h, target, status);
      const next = track(h.bot.onStart());
      await flush();
      assert.equal(next.settled, true);
      assert.equal(next.error, undefined);
    });
  }

  for (const status of [200, 500]) {
    test(`${target}: response ${status} with rejecting cancellation keeps the received status`, async (t) => {
      const h = await alertHarness(t);
      const body = rejectingBody(status);
      let used = false;
      h.setTransport(async (post) => {
        if (!used && sender(post) === target) { used = true; return body.response; }
        return new Response(null, { status: 204 });
      });
      await boundedTick(t, h);
      assert.equal(used, true, "the intended sender reaches the adverse response");
      assert.equal(body.state.cancels, 1, "cleanup is attempted once");
      assertCore(h);
      assertAttempts(h);
      assertWebhookStatus(h, target, status);
      const count = h.posts.length;
      await h.tick();
      assert.equal(h.posts.length, count, "rejected cleanup is not a retry");
      assertWebhookStatus(h, target, status);
    });
  }

  for (const late of ["reject", "response"] as const) {
    test(`${target}: abort-ignoring fetch settles the turn; late ${late} is inert`, async (t) => {
      const h = await alertHarness(t, { probeDelay: 5_500 });
      const body = h.bodyResponse();
      const fetch = h.deferred(body.response);
      let blockedPost: Post | undefined;
      h.setTransport(async (post) => {
        if (!blockedPost && sender(post) === target) { blockedPost = post; return fetch.promise; }
        return new Response(null, { status: 204 });
      });
      await boundedTick(t, h);
      assert.ok(blockedPost, "the intended sender starts exactly one uncooperative attempt");
      assertCore(h);
      assertAttempts(h);
      const count = h.posts.length;
      if (late === "reject") fetch.reject();
      else fetch.resolve();
      await advance(t, 60_000);
      assert.equal(h.posts.length, count, "late transport settlement cannot create another attempt");
      if (late === "response") {
        assert.equal(body.state.cancels, 1, "late reply body is released without awaiting its cancellation");
        body.cancel.reject();
        await flush();
      }
      assertAttempts(h);
      const next = track(h.tick());
      await advance(t, TURN_LIMIT_MS);
      assert.equal(next.settled, true, "next owned sampling turn is not held by the old transport");
      assert.equal(next.error, undefined);
      assert.equal(h.posts.length, count, "unchanged observations never retry an ambiguous attempt");
    });
  }
}

for (const env of [
  { OPS_ALERT_FORWARDING: "off" },
  { OPS_ALERT_CHANNEL_ID: "https://example.invalid/api/webhooks/123/synthetic" },
  { OPS_ALERT_CHANNEL_ID: `${CHANNEL_ID}?token=synthetic` },
  { DISCORD_TOKEN: undefined },
]) {
  test(`refused forwarding stays durable and log-only: ${JSON.stringify(env)}`, async (t) => {
    const h = await alertHarness(t, { env });
    await boundedTick(t, h);
    assertCore(h);
    assert.deepEqual(h.posts, [], "invalid URL or disabled forwarding never leaves the Worker");
    assertAttempts(h);
    if (env.OPS_ALERT_CHANNEL_ID) assert.ok(h.logs.every((line) => !line.includes(env.OPS_ALERT_CHANNEL_ID!)));
  });
}

test("failed readiness persistence never publishes that transition; successor still schedules", async (t) => {
  const h = await alertHarness(t);
  h.failWrite("two-bot:readiness");
  const work = track(h.tick());
  await advance(t, TURN_LIMIT_MS);
  assert.equal(work.settled, true, "storage refusal is bounded too");
  assert.equal(h.values.has("two-bot:readiness"), false);
  assert.equal(h.events().filter((event) => event.event === "container_unready_alert").length, 0);
  assert.ok(h.posts.every((post) => sender(post) !== "readiness"), "no unpersisted readiness POST");
  assert.equal(h.schedules.mock.callCount(), 1);
  assert.equal(h.pending().length, 1);
  assertAttempts(h);
});
