import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { TwoBotContainer, type Env } from "../src/index.ts";
import { OWNER_KEY } from "../src/ownership.ts";
import { EMPTY_STATE, type MetricsAlertState } from "../src/alert-rules.ts";
import { metricsBody } from "./fixtures/metrics.ts";

const ID = "deployment-A";
const CONTROL_TOKEN = "synthetic-control-token-not-a-secret-12345";
const ACTIVE_OWNER = {
  deploymentId: ID, epoch: 1, phase: "active", actor: "fixture-operator",
  timestamp: "2026-10-01T00:00:00.000Z", oldEpoch: 0, oldDeploymentId: null,
};
const METRICS_KEY = "two-bot:metrics-alerts";
// Webhook id/token stay separate constants so the no-echo assertion below
// never passes a URL-shaped string to a substring check (CodeQL
// js/incomplete-url-substring-sanitization).
const WEBHOOK_ID = "123456789012345678";
const WEBHOOK_TOKEN = "synthetic-token-not-a-secret";
const WEBHOOK_URL = `https://discord.com/api/webhooks/${WEBHOOK_ID}/${WEBHOOK_TOKEN}`;
const BODY_MARKER = "synthetic-secret-body-marker";

const WORKER_ENV = {
  CF_VERSION_METADATA: { id: ID },
  OWNERSHIP_CONTROL_TOKEN: CONTROL_TOKEN,
  DISCORD_TOKEN: "synthetic-discord-token",
  DATABASE_URL: "synthetic-database-value",
  GUILD_ID: "111222333444555666",
  KEEPALIVE_SECONDS: "60",
  UNREADY_ALERT_FAILURES: "1000",
  OPS_ALERT_CHANNEL_ID: WEBHOOK_ID,
  OPS_ALERT_FORWARDING: "on",
};

type MetricsFixture = (signal: AbortSignal | undefined) => Promise<Response>;
const VALID: MetricsFixture = async () => new Response(metricsBody());
const NON_OK: MetricsFixture = async () => new Response(BODY_MARKER, { status: 503 });

async function harness(t: TestContext, options: {
  env?: Partial<typeof WORKER_ENV>;
  values?: Map<string, unknown>;
  webhook?: () => Promise<Response>;
} = {}) {
  const database = new DatabaseSync(":memory:");
  t.after(() => database.close());
  const logs: string[] = [];
  for (const method of ["log", "warn", "error"] as const) {
    t.mock.method(console, method, (...args: unknown[]) => {
      logs.push(args.map(String).join(" "));
    });
  }
  const values = options.values ?? new Map<string, unknown>([[OWNER_KEY, ACTIVE_OWNER]]);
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
  const bot = new TwoBotContainer(
    ctx as unknown as DurableObjectState<{}>,
    { ...WORKER_ENV, ...options.env } as unknown as Env,
  );
  await Promise.all(gates);

  let metrics: MetricsFixture = VALID;
  const signals: (AbortSignal | undefined)[] = [];
  t.mock.method(bot, "containerFetch", (input: unknown, init?: RequestInit) => {
    const path = new URL(typeof input === "string" ? input : (input as Request).url).pathname;
    if (path !== "/metrics") return Promise.resolve(new Response(null, { status: 200 }));
    const signal = init?.signal ?? (input instanceof Request ? input.signal : undefined);
    signals.push(signal);
    return metrics(signal);
  });

  const posts: { url: string; content: string }[] = [];
  t.mock.method(globalThis, "fetch", async (url: URL, init?: RequestInit) => {
    const body = typeof init?.body === "string" ? JSON.parse(init.body) as { content?: string } : {};
    posts.push({ url: String(url), content: body.content ?? "" });
    return options.webhook ? options.webhook() : new Response(null, { status: 204 });
  });

  const tick = async () => {
    await bot.onStart();
    const [pending] = await bot.listSchedules<{ startedAt: number }>("keepalive");
    assert.ok(pending, "keepalive armed before tick");
    // AbortSignal.timeout is unref'ed; keep the loop alive for stalled scrapes.
    const guard = setTimeout(() => {}, 1000);
    try {
      await bot.keepalive(pending.payload!, pending);
    } finally {
      clearTimeout(guard);
    }
  };

  return {
    bot, logs, values, posts, signals, tick,
    setMetrics: (next: MetricsFixture) => { metrics = next; },
    scrapeLossPosts: () => posts.filter((p) => p.content.includes("metrics_scrape_lost")),
    events: () => logs.filter((line) => line.startsWith("{")).map((line) => JSON.parse(line) as { event?: string; content?: string }),
    assertNoBodyEcho: () => {
      assert.ok(logs.every((line) => !line.includes(BODY_MARKER)), "scrape bodies never reach logs");
      assert.ok(posts.every((p) => !p.content.includes(BODY_MARKER)), "scrape bodies never reach notifications");
      assert.ok(logs.every((line) => !line.includes(WEBHOOK_ID)), "webhook id never reaches logs");
      assert.ok(logs.every((line) => !line.includes(WEBHOOK_TOKEN)), "webhook token never reaches logs");
    },
  };
}

function shrinkDeadline(t: TestContext) {
  const realTimeout = AbortSignal.timeout;
  return t.mock.method(AbortSignal, "timeout", (ms: number) => realTimeout(ms === 6000 ? 30 : ms));
}

function stalledStream(prefix: string) {
  let pulled = false;
  return new ReadableStream<Uint8Array>({
    pull(controller) {
      if (!pulled) {
        pulled = true;
        controller.enqueue(new TextEncoder().encode(prefix));
        return;
      }
      return new Promise<void>(() => {});
    },
    cancel() { return new Promise<void>(() => {}); },
  }, { highWaterMark: 0 });
}

function paddedMetrics(bytes: number): string {
  const body = metricsBody();
  return body + "#" + "x".repeat(bytes - body.length - 2) + "\n";
}

test("scrape loss: one failed scrape stays quiet, the third consecutive failure tickets once", async (t) => {
  const h = await harness(t);
  h.setMetrics(NON_OK);
  await h.tick();
  assert.deepEqual(h.posts, [], "one failed scrape stays quiet");
  await h.tick();
  assert.deepEqual(h.posts, [], "two failed scrapes stay quiet");
  await h.tick();
  assert.equal(h.posts.length, 1, "three consecutive failures emit one transition");
  assert.match(h.posts[0]!.content, /ALERT metrics_scrape_lost \(ticket\)/);
  assert.ok(h.posts[0]!.content.includes("runbook.md#alert-metrics-scrape-lost"),
    "the ticket carries the scrape-loss runbook deep link");
  assert.equal(h.posts[0]!.url, `https://discord.com/api/v10/channels/${WEBHOOK_ID}/messages`, "the validated ops channel is used");
  assert.notEqual(h.posts[0]!.url, WEBHOOK_URL, "the legacy credential URL never reaches fetch");
  h.assertNoBodyEcho();
});

test("scrape loss: a retried keepalive task counts as one sample", async (t) => {
  const h = await harness(t);
  h.setMetrics(NON_OK);
  await h.bot.onStart();
  const [task] = await h.bot.listSchedules<{ startedAt: number }>("keepalive");
  assert.ok(task, "keepalive armed before tick");
  for (let attempt = 0; attempt < 3; attempt++) await h.bot.keepalive(task.payload!, task);
  assert.deepEqual(h.posts, [], "three attempts of one task are one failed scrape");
  const stored = h.values.get("two-bot:metrics-scrape-loss") as { streak: number } | undefined;
  assert.equal(stored?.streak, 1);
});

test("scrape loss: repeated failures after firing emit no duplicate ticket", async (t) => {
  const h = await harness(t);
  h.setMetrics(NON_OK);
  for (let i = 0; i < 8; i++) await h.tick();
  assert.equal(h.scrapeLossPosts().length, 1);
  assert.equal(h.posts.length, 1, "no other transition rides along");
  h.assertNoBodyEcho();
});

test("scrape loss: a failing webhook does not replay the persisted transition", async (t) => {
  const h = await harness(t, { webhook: async () => { throw new Error("synthetic webhook failure"); } });
  h.setMetrics(NON_OK);
  await h.tick();
  await h.tick();
  await h.tick();
  assert.equal(h.scrapeLossPosts().length, 1, "one attempt for the firing transition");
  await h.tick();
  assert.equal(h.scrapeLossPosts().length, 1, "persisted before notify: no replay after a webhook failure");
});

test("scrape loss: a valid scrape before firing silently resets the streak", async (t) => {
  const h = await harness(t);
  h.setMetrics(NON_OK);
  await h.tick();
  await h.tick();
  h.setMetrics(VALID);
  await h.tick();
  assert.deepEqual(h.posts, [], "recovery before firing is silent (no RESOLVED)");
  h.setMetrics(NON_OK);
  await h.tick();
  await h.tick();
  assert.deepEqual(h.posts, [], "the streak restarted: two new failures stay quiet");
  await h.tick();
  assert.equal(h.scrapeLossPosts().length, 1, "the third consecutive new failure tickets");
});

test("scrape loss: first valid scrape after firing resolves once, then a new incident can fire", async (t) => {
  const h = await harness(t);
  h.setMetrics(NON_OK);
  await h.tick();
  await h.tick();
  await h.tick();
  assert.equal(h.scrapeLossPosts().length, 1);
  h.setMetrics(VALID);
  await h.tick();
  assert.equal(h.posts.length, 2, "exactly one recovery transition");
  assert.match(h.posts[1]!.content, /RESOLVED metrics_scrape_lost/);
  await h.tick();
  assert.equal(h.posts.length, 2, "recovery is not repeated on later valid scrapes");
  h.setMetrics(NON_OK);
  await h.tick();
  await h.tick();
  await h.tick();
  assert.equal(h.scrapeLossPosts().filter((p) => p.content.includes("ALERT")).length, 2,
    "clearing scrape-loss state lets a later sustained loss ticket again");
});

test("scrape loss: streak and firing incident survive Durable Object reconstruction", async (t) => {
  const first = await harness(t);
  first.setMetrics(NON_OK);
  await first.tick();
  await first.tick();
  assert.deepEqual(first.posts, []);
  const second = await harness(t, { values: first.values });
  second.setMetrics(NON_OK);
  await second.tick();
  assert.equal(second.scrapeLossPosts().length, 1,
    "the third consecutive failure tickets even across reconstruction");
  const third = await harness(t, { values: first.values });
  third.setMetrics(VALID);
  await third.tick();
  assert.equal(third.posts.length, 1);
  assert.match(third.posts[0]!.content, /RESOLVED metrics_scrape_lost/);
});

const FAILURE_MODES: Record<string, MetricsFixture> = {
  "non-OK": NON_OK,
  "transport rejection": async () => { throw new Error(BODY_MARKER); },
  "invalid exposition": async () => new Response(`${metricsBody()}${BODY_MARKER}\n`),
  "partial exposition": async () => new Response('two_bot_job_consecutive_failures{job="rank"} 0\n'),
  "oversized body": async () => new Response(paddedMetrics(128 * 1024 + 1024)),
  "interrupted stream": async () => new Response(new ReadableStream<Uint8Array>({
    pull(controller) { controller.error(new Error(BODY_MARKER)); },
  }, { highWaterMark: 0 })),
};

for (const [mode, fixture] of Object.entries(FAILURE_MODES)) {
  test(`scrape loss: three consecutive ${mode} scrapes ticket once without echoing bodies`, async (t) => {
    const h = await harness(t);
    h.setMetrics(fixture);
    await h.tick();
    await h.tick();
    assert.deepEqual(h.scrapeLossPosts(), [], `${mode}: below threshold stays quiet`);
    await h.tick();
    assert.equal(h.scrapeLossPosts().length, 1, `${mode}: third consecutive failure tickets`);
    assert.match(h.scrapeLossPosts()[0]!.content, /ALERT metrics_scrape_lost \(ticket\)/);
    h.assertNoBodyEcho();
  });
}

for (const mode of ["stalled fetch", "stalled body"] as const) {
  test(`scrape loss: three consecutive ${mode} scrapes ticket once inside the deadline`, async (t) => {
    const timeout = shrinkDeadline(t);
    const h = await harness(t);
    h.setMetrics(mode === "stalled fetch"
      ? () => new Promise<Response>(() => {})
      : async () => new Response(stalledStream(metricsBody())));
    await h.tick();
    await h.tick();
    await h.tick();
    assert.equal(h.scrapeLossPosts().length, 1, `${mode}: the bounded deadline turns stalls into failures`);
    assert.ok(h.signals.every((signal) => signal?.aborted), "every stalled scrape hit its deadline");
    assert.ok(timeout.mock.calls.some((call) => call.arguments[0] === 6000),
      "the existing six-second scrape deadline is retained");
  });
}

test("scrape loss: forwarding off persists and logs the transitions without posting", async (t) => {
  const h = await harness(t, { env: { OPS_ALERT_FORWARDING: "off" } });
  h.setMetrics(NON_OK);
  await h.tick();
  await h.tick();
  await h.tick();
  assert.deepEqual(h.posts, [], "forwarding off posts nothing");
  const fired = h.events().filter((e) => e.event === "metrics_alert" && e.content?.includes("ALERT metrics_scrape_lost"));
  assert.equal(fired.length, 1, "the muted firing transition is still logged once");
  h.setMetrics(VALID);
  await h.tick();
  assert.deepEqual(h.posts, []);
  const resolved = h.events().filter((e) => e.event === "metrics_alert" && e.content?.includes("RESOLVED metrics_scrape_lost"));
  assert.equal(resolved.length, 1, "the muted recovery is still logged once");
});

test("scrape loss: failed scrapes never resolve an already-firing metric incident", async (t) => {
  const h = await harness(t);
  const prior: MetricsAlertState = { ...structuredClone(EMPTY_STATE), firing: ["job_consecutive_failures:rank"] };
  h.values.set(METRICS_KEY, prior);
  h.setMetrics(NON_OK);
  await h.tick();
  await h.tick();
  await h.tick();
  assert.equal(h.posts.length, 1, "only the scrape-loss ticket is emitted");
  assert.match(h.posts[0]!.content, /ALERT metrics_scrape_lost \(ticket\)/);
  assert.ok(!h.posts.some((p) => p.content.includes("RESOLVED job_consecutive_failures:rank")),
    "missing evidence never resolves the metric incident");
  const stored = h.values.get(METRICS_KEY) as MetricsAlertState;
  assert.ok(stored.firing.includes("job_consecutive_failures:rank"),
    "the metric incident stays firing through sustained scrape loss");
  h.setMetrics(async () => new Response(metricsBody(3)));
  await h.tick();
  const resolvedLoss = h.posts.filter((p) => p.content.includes("RESOLVED metrics_scrape_lost"));
  assert.equal(resolvedLoss.length, 1, "scrape-loss recovery is reported once");
  assert.ok(!h.posts.some((p) => p.content.includes("RESOLVED job_consecutive_failures:rank")),
    "scrape-loss recovery does not clear the still-failing job");
  const after = h.values.get(METRICS_KEY) as MetricsAlertState;
  assert.ok(after.firing.includes("job_consecutive_failures:rank"),
    "metric-rule state is cleared only by metric evidence, not by scrape recovery");
  h.assertNoBodyEcho();
});

test("scrape loss: runbook anchor states the threshold, diagnostics and missing-evidence behavior", () => {
  const text = readFileSync(new URL("../../docs/runbook.md", import.meta.url), "utf8");
  const heading = /^#{2,4} Alert: metrics scrape lost$/m.exec(text);
  assert.ok(heading, "docs/runbook.md has an 'Alert: metrics scrape lost' heading (#alert-metrics-scrape-lost)");
  const section = text.slice(heading!.index, text.indexOf("\n#", heading!.index + 1));
  assert.match(section, /(\b3\b|three) consecutive/i, "the exact 3-consecutive-failures threshold is stated");
  assert.match(section, /\/ops\/metrics|\/metrics|readyz/, "a diagnostic read path is named");
  assert.match(section, /never resolves|does not resolve|missing evidence/i,
    "the honest missing-evidence behavior is stated");
});
