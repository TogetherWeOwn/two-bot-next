import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import worker, { TwoBotContainer, type Env } from "../src/index.ts";
import { DEPLOYMENT_HEADER, OWNER_KEY } from "../src/ownership.ts";
import { OPS_AUDIT_SEQ_KEY, OPS_CONFIG_KEY } from "../src/ops-control.ts";

const ID = "deployment-A";
const REQUEST_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const SCRAPE_TOKEN = "synthetic-scrape-token-not-a-secret-00001";
const CONTROL_TOKEN = "synthetic-control-token-not-a-secret-0001";
const OPS_TOKEN = "synthetic-ops-token-not-a-secret-00000001";
const MCP_TOKEN = "synthetic-mcp-token-not-a-secret-00000001";
const UPSTREAM_SECRET = "synthetic-upstream-error-text";
const BODY_SECRET = "synthetic-request-body-text";
const QUERY_SECRET = "synthetic-query-text";
const SIGNATURE = "synthetic-progress-signature";
const PRIVATE = [
  SCRAPE_TOKEN, CONTROL_TOKEN, OPS_TOKEN, MCP_TOKEN, UPSTREAM_SECRET, BODY_SECRET, QUERY_SECRET, SIGNATURE,
  "203.0.113.",
];
const OWNER = {
  deploymentId: ID, epoch: 1, phase: "active", actor: "fixture-operator",
  timestamp: "2026-10-01T00:00:00.000Z", oldEpoch: 0, oldDeploymentId: null,
};
const SIGNED = {
  "x-two-key-id": "synthetic-progress-key", "x-two-timestamp": "1700000000",
  "x-two-nonce": "synthetic-nonce-0123456789abcdef", "x-two-signature": SIGNATURE,
};
const OPS_READ_DEADLINE_MS = 6_000;

let clients = 0;

async function harness(t: TestContext) {
  const database = new DatabaseSync(":memory:");
  t.after(() => database.close());
  const lines: string[] = [];
  for (const method of ["log", "warn", "error"] as const) {
    t.mock.method(console, method, (...args: unknown[]) => { lines.push(args.map(String).join(" ")); });
  }
  const values = new Map<string, unknown>([[OWNER_KEY, OWNER]]);
  const gates: Promise<unknown>[] = [];
  const container = {
    running: false,
    async destroy() { this.running = false; },
    start() { this.running = true; },
    monitor: () => new Promise<void>(() => {}),
    getTcpPort: () => ({ async fetch() { throw new Error("containerFetch is mocked"); } }),
  };
  const ctx = {
    exports: { ContainerProxy: () => ({ fetch: () => { throw new Error("unexpected outbound request"); } }) },
    id: { toString: () => "synthetic-do-id" },
    container,
    storage: {
      get: async (key: string) => values.get(key),
      put: async (key: string | Record<string, unknown>, value?: unknown) => {
        for (const [k, v] of Object.entries(typeof key === "string" ? { [key]: value } : key)) values.set(k, v);
      },
      delete: async (key: string) => values.delete(key),
      kv: {
        get: (key: string) => values.get(key),
        put: (key: string, value: unknown) => { values.set(key, value); },
        delete: (key: string) => values.delete(key),
      },
      sql: {
        exec: (query: string, ...bindings: (string | number | null)[]) => database.prepare(query).all(...bindings),
      },
      setAlarm: async () => {},
      deleteAlarm: async () => {},
      sync: async () => {},
    },
    blockConcurrencyWhile<T>(callback: () => Promise<T>) {
      const gate = callback();
      gates.push(gate);
      return gate;
    },
  };
  const env = {
    CF_VERSION_METADATA: { id: ID }, GUILD_ID: "111222333444555666", KEEPALIVE_SECONDS: "60",
    DISCORD_TOKEN: "synthetic-discord-token", DATABASE_URL: "synthetic-database-value",
    OWNERSHIP_CONTROL_TOKEN: CONTROL_TOKEN, METRICS_SCRAPE_TOKEN: SCRAPE_TOKEN, MCP_TOKEN,
    OPS_CONTROL_TOKEN: OPS_TOKEN, OPS_CONFIG_WRITES_ENABLED: "1", OPS_KILLSWITCH_ENABLED: "1",
  };
  const bot = new TwoBotContainer(ctx as unknown as DurableObjectState<{}>, env as unknown as Env);
  await Promise.all(gates);
  lines.length = 0;
  const edge = { ...env, TWO_BOT: { getByName: () => bot } } as unknown as Env;
  const send = (path: string, init: RequestInit = {}, versioned: Env = edge) => {
    const request = new Request(`https://worker.invalid${path}`, init);
    request.headers.set("x-request-id", REQUEST_ID);
    // A client of its own, so the shared rate limits never decide a case.
    request.headers.set("cf-connecting-ip", `203.0.113.${++clients}`);
    return worker.fetch(request, versioned, {} as ExecutionContext);
  };
  const events = (name: string) => lines.flatMap((line) => {
    try { return [JSON.parse(line) as Record<string, unknown>]; } catch { return []; }
  }).filter((record) => record.event === name);
  const assertPrivate = () => {
    for (const value of PRIVATE) assert.ok(!lines.join("\n").includes(value), `a log line contains ${value}`);
  };
  return { bot, container, edge, values, send, events, assertPrivate };
}

const bearer = (token: string) => ({ authorization: `Bearer ${token}` });

const ROUTES = [
  { path: "/ops/metrics", logged: "/metrics", headers: bearer(SCRAPE_TOKEN), body: "metrics unavailable\n" },
  { path: "/ops/summary", logged: "/ops/summary", headers: bearer(SCRAPE_TOKEN), body: "summary unavailable\n" },
  { path: "/ops/gateway", logged: "/ops/gateway", headers: bearer(SCRAPE_TOKEN), body: "ops unavailable\n" },
  { path: "/ops/backfill", logged: "/ops/backfill", headers: bearer(SCRAPE_TOKEN), body: "ops unavailable\n" },
  { path: "/ops/backfill/progress", logged: "/ops/backfill/progress", headers: SIGNED, body: "ops unavailable\n" },
];

/** Expires the ops read deadline on demand. A native timeout signal is unref'd, so Node can exit before it fires. */
function manualDeadline(t: TestContext): () => void {
  const deadline = new AbortController();
  const timeout = AbortSignal.timeout;
  t.mock.method(AbortSignal, "timeout", (ms: number) =>
    ms === OPS_READ_DEADLINE_MS ? deadline.signal : timeout.call(AbortSignal, ms));
  return () => deadline.abort(new DOMException("synthetic deadline", "TimeoutError"));
}

/** Expires the deadline at the first read; a zero high-water mark keeps the stream from pulling before that. */
const stalled = (expire: () => void) => new ReadableStream<Uint8Array>({
  pull() { expire(); return new Promise<void>(() => {}); },
}, { highWaterMark: 0 });

const FAILURES: { name: string; upstream: (expire: () => void) => Promise<Response>; status: number; detail: Record<string, unknown> }[] = [
  { name: "a fetch that throws", status: 504, detail: { reason: "fetch_failed" },
    upstream: async () => { throw new Error(UPSTREAM_SECRET); } },
  { name: "a fetch that never answers", status: 504, detail: { reason: "timeout" },
    upstream: (expire) => { expire(); return new Promise<Response>(() => {}); } },
  { name: "a refused upstream status", status: 504, detail: { reason: "upstream_status", upstream_status: 500 },
    upstream: async () => new Response(UPSTREAM_SECRET, { status: 500 }) },
  { name: "a body that never ends", status: 504, detail: { reason: "timeout" },
    upstream: async (expire) => new Response(stalled(expire)) },
  { name: "a body that breaks", status: 504, detail: { reason: "body_failed" },
    upstream: async () => new Response(new ReadableStream({ pull(c) { c.error(new Error(UPSTREAM_SECRET)); } })) },
  { name: "a body over the limit", status: 502, detail: { reason: "body_too_large" },
    upstream: async () => new Response(new Uint8Array(4 * 1024 * 1024)) },
];

for (const route of ROUTES) {
  for (const failure of FAILURES) {
    test(`${route.path} logs ${failure.name} once with the response's request id`, async (t) => {
      const h = await harness(t);
      const expire = manualDeadline(t);
      t.mock.method(h.bot, "containerFetch", () => failure.upstream(expire));
      const response = await h.send(`${route.path}?view=${QUERY_SECRET}`, { headers: route.headers });
      assert.equal(response.status, failure.status);
      assert.equal(response.headers.get("x-request-id"), REQUEST_ID);
      assert.equal(await response.text(), `${route.body}Ref: ${REQUEST_ID}\n`);
      assert.deepEqual(h.events("ops_proxy_failed"), [{
        event: "ops_proxy_failed", path: route.logged, status: failure.status, ...failure.detail, request_id: REQUEST_ID,
      }]);
      h.assertPrivate();
    });
  }

  test(`${route.path} logs no proxy failure for a healthy answer`, async (t) => {
    const h = await harness(t);
    t.mock.method(h.bot, "containerFetch", async () => new Response("{}"));
    const response = await h.send(route.path, { headers: route.headers });
    assert.equal(response.status, 200);
    assert.equal(await response.text(), "{}");
    assert.deepEqual(h.events("ops_proxy_failed"), []);
  });
}

test("a progress read the container refuses as unauthorized is not a proxy failure", async (t) => {
  const h = await harness(t);
  t.mock.method(h.bot, "containerFetch", async () => new Response(UPSTREAM_SECRET, { status: 401 }));
  const response = await h.send("/ops/backfill/progress", { headers: SIGNED });
  assert.equal(response.status, 401);
  assert.deepEqual(h.events("ops_proxy_failed"), []);
});

test("a failed MCP audit read logs the id of the MCP response", async (t) => {
  const h = await harness(t);
  t.mock.method(h.bot, "containerFetch", async () => new Response(UPSTREAM_SECRET, { status: 500 }));
  const response = await h.send("/mcp", {
    method: "POST", headers: { ...bearer(MCP_TOKEN), "content-type": "application/json" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "get_audit", arguments: {} } }),
  });
  assert.equal(response.headers.get("x-request-id"), REQUEST_ID);
  assert.deepEqual(await response.json(), { jsonrpc: "2.0", id: 1, error: { code: -32000, message: "container request failed" } });
  assert.deepEqual(h.events("ops_proxy_failed"), [{
    event: "ops_proxy_failed", path: "/ops/audit", status: 504, reason: "upstream_status", upstream_status: 500, request_id: REQUEST_ID,
  }]);
  h.assertPrivate();
});

const change = (value: Record<string, unknown>) => ({ method: "POST", body: JSON.stringify(value) });

test("ownership refusals log the response's request id at the object and at the edge", async (t) => {
  const h = await harness(t);
  const other = { deploymentId: "deployment-B", oldDeploymentId: null };
  const control = { headers: bearer(CONTROL_TOKEN),
    ...change({ action: "takeover", expectedEpoch: 7, actor: "fixture-operator", note: BODY_SECRET }) };
  const cases: { reason: string; status: number; path: string; init: RequestInit; edge?: Env; owner?: unknown }[] = [
    { reason: "epoch_conflict", status: 409, path: "/internal/ownership", init: control },
    { reason: "deployment_id_missing", status: 503, path: "/internal/ownership", init: control,
      edge: { ...h.edge, CF_VERSION_METADATA: undefined } as unknown as Env },
    ...ROUTES.map(({ path, headers }) =>
      ({ reason: "not_owner", status: 503, path, init: { headers }, owner: { ...OWNER, ...other } })),
    { reason: "not_owner", status: 503, path: "/readyz", init: {}, owner: { ...OWNER, ...other } },
    { reason: "deployment_id_missing", status: 503, path: "/ops/config", init: { headers: bearer(OPS_TOKEN) },
      edge: { ...h.edge, CF_VERSION_METADATA: undefined } as unknown as Env },
  ];
  for (const { reason, status, path, init, edge, owner } of cases) {
    const seen = h.events("ownership_refused").length;
    h.values.set(OWNER_KEY, owner ?? OWNER);
    const response = await h.send(path, init, edge ?? h.edge);
    assert.equal(response.status, status, path);
    assert.equal(response.headers.get("x-request-id"), REQUEST_ID);
    assert.deepEqual(await response.json(), { error: "ownership_fenced", reason });
    assert.deepEqual(h.events("ownership_refused").slice(seen),
      [{ event: "ownership_refused", reason, request_id: REQUEST_ID }], path);
  }
  h.assertPrivate();
});

test("ownership refusals behind signed ingress keep the envelope's request id", async (t) => {
  const h = await harness(t);
  h.values.set(OWNER_KEY, { ...OWNER, deploymentId: "deployment-B" });
  Object.assign((h.bot as unknown as { env: object }).env, { TWO_INTERNAL_ACTIONS: "1", INTERNAL_ACTIONS_INGRESS: "1" });
  const response = await h.bot.fetch(new Request("https://worker.invalid/internal/actions", {
    method: "POST",
    headers: { ...SIGNED, "x-two-signature": `sha256=${"a".repeat(64)}`, "content-type": "application/json",
      "x-request-id": REQUEST_ID, [DEPLOYMENT_HEADER]: ID },
    body: JSON.stringify({ action: BODY_SECRET }),
  }));
  assert.equal(response.status, 503);
  assert.equal((await response.json() as { request_id: string }).request_id, REQUEST_ID);
  assert.deepEqual(h.events("ownership_refused"), [{ event: "ownership_refused", reason: "not_owner", request_id: REQUEST_ID }]);
  h.assertPrivate();
});

test("ops refusals and accepted ops changes log the response's request id", async (t) => {
  const h = await harness(t);
  const put = (expectedEpoch: number) => ({ method: "PUT", headers: bearer(OPS_TOKEN),
    body: JSON.stringify({ overrides: { TWO_ANNOUNCEMENTS: BODY_SECRET }, expectedEpoch, actor: "fixture-operator" }) });
  const fences = { automation: false, automod: false, publish: false, gateway_park: false };
  const kill = (expectedEpoch: number) => ({ headers: bearer(OPS_TOKEN),
    ...change({ fences, expectedEpoch, actor: "fixture-operator" }) });
  const read = { headers: bearer(OPS_TOKEN) };
  const step = async (path: string, init: RequestInit, status: number, event: string, detail: object, body?: object) => {
    const seen = h.events(event).length;
    const response = await h.send(path, init);
    assert.equal(response.status, status, path);
    assert.equal(response.headers.get("x-request-id"), REQUEST_ID);
    const answer = await response.json();
    if (body) assert.deepEqual(answer, body);
    assert.deepEqual(h.events(event).slice(seen), [{ event, ...detail, request_id: REQUEST_ID }], path);
  };
  const refusal = "ops_control_refused";
  const conflict = { error: "ops_conflict", reason: "epoch_conflict" };
  await step("/ops/config", put(0), 200, "ops_config_put", { epoch: 1, actor: "fixture-operator" });
  await step("/ops/config", put(0), 409, refusal, { reason: "epoch_conflict" }, conflict);
  await step("/ops/kill-switch", kill(0), 200, "ops_kill_switch", { epoch: 1, actor: "fixture-operator" });
  await step("/ops/kill-switch", kill(0), 409, refusal, { reason: "epoch_conflict" }, conflict);

  h.values.set(OPS_AUDIT_SEQ_KEY, -1);
  await step("/ops/config", put(1), 503, refusal, { reason: "storage_invalid" },
    { error: "ops_unavailable", reason: "storage_invalid", code: "storage_invalid", next_action: "escalate_storage" });
  h.values.set(OPS_CONFIG_KEY, { epoch: "bad" });
  await step("/ops/config", read, 503, refusal, { reason: "storage_invalid" });

  const reviews = (h.bot as unknown as { deletionReviews: object }).deletionReviews;
  t.mock.method(reviews as { all: () => unknown }, "all", () => { throw new Error(UPSTREAM_SECRET); });
  await step("/ops/deletion-reviews", read, 503, refusal, { reason: "operation_failed" },
    { error: "ops_unavailable", reason: "operation_failed" });
  h.assertPrivate();
});
