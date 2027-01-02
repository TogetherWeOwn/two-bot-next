import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import worker, { TwoBotContainer, type Env } from "../src/index.ts";
import { OWNER_KEY } from "../src/ownership.ts";
import { isRequestId } from "../src/request-id.ts";

const ID = "deployment-A";
const SCRAPE_TOKEN = "synthetic-scrape-token-not-a-secret-00001";
const OPS_TOKEN = "synthetic-ops-token-not-a-secret-00000001";
const MCP_TOKEN = "synthetic-mcp-token-not-a-secret-00000001";
const OWNER = {
  deploymentId: ID, epoch: 1, phase: "active", actor: "fixture-operator",
  timestamp: "2026-10-01T00:00:00.000Z", oldEpoch: 0, oldDeploymentId: null,
};
const SCRAPE = { authorization: `Bearer ${SCRAPE_TOKEN}` };
const OPS = { authorization: `Bearer ${OPS_TOKEN}` };
const MCP = { authorization: `Bearer ${MCP_TOKEN}`, "content-type": "application/json" };
const SIGNED = {
  "x-two-key-id": "synthetic-progress-key", "x-two-timestamp": "1700000000",
  "x-two-nonce": "synthetic-nonce-0123456789abcdef", "x-two-signature": "synthetic-progress-signature",
};
const ROUTES = [
  { path: "/ops/metrics", logged: "/metrics", headers: SCRAPE, body: "metrics unavailable\n" },
  { path: "/ops/summary", logged: "/ops/summary", headers: SCRAPE, body: "summary unavailable\n" },
  { path: "/ops/gateway", logged: "/ops/gateway", headers: SCRAPE, body: "ops unavailable\n" },
  { path: "/ops/backfill", logged: "/ops/backfill", headers: SCRAPE, body: "ops unavailable\n" },
  { path: "/ops/backfill/progress", logged: "/ops/backfill/progress", headers: SIGNED, body: "ops unavailable\n" },
];

/** The real Worker in front of the real Durable Object class, whose container answers every read with a 500. */
async function failingOps(t: TestContext) {
  const database = new DatabaseSync(":memory:");
  t.after(() => database.close());
  const values = new Map<string, unknown>([[OWNER_KEY, OWNER]]);
  const gates: Promise<unknown>[] = [];
  const ctx = {
    exports: { ContainerProxy: () => ({ fetch: () => { throw new Error("unexpected outbound request"); } }) },
    id: { toString: () => "synthetic-do-id" },
    container: { running: false, monitor: () => new Promise<void>(() => {}) },
    storage: {
      get: async (key: string) => values.get(key),
      put: async (key: string, value: unknown) => { values.set(key, value); },
      delete: async (key: string) => values.delete(key),
      kv: {
        get: (key: string) => values.get(key),
        put: (key: string, value: unknown) => { values.set(key, value); },
        delete: (key: string) => values.delete(key),
      },
      sql: { exec: (query: string, ...bindings: (string | number | null)[]) => database.prepare(query).all(...bindings) },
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
    METRICS_SCRAPE_TOKEN: SCRAPE_TOKEN, OPS_CONTROL_TOKEN: OPS_TOKEN, MCP_TOKEN,
    OPS_CONFIG_WRITES_ENABLED: "1", OPS_KILLSWITCH_ENABLED: "1",
  };
  const bot = new TwoBotContainer(ctx as unknown as DurableObjectState<{}>, env as unknown as Env);
  await Promise.all(gates);
  const upstreamIds: (string | null)[] = [];
  t.mock.method(bot, "containerFetch", async (input: Request | string, init?: RequestInit) => {
    const headers = input instanceof Request ? input.headers : new Headers(init?.headers);
    upstreamIds.push(headers.get("x-request-id"));
    return new Response("synthetic upstream error", { status: 500 });
  });
  const errors = t.mock.method(console, "error", () => {});
  const warns = t.mock.method(console, "warn", () => {});
  const jsonLines = (mock: typeof errors) => mock.mock.calls.map((call) => String((call.arguments as unknown[])[0]))
    .filter((line) => line.startsWith("{")).map((line) => JSON.parse(line) as unknown);
  return {
    send: (path: string, headers: Record<string, string>, init: RequestInit = {}) => worker.fetch(
      new Request(`https://worker.invalid${path}`, { ...init, headers }),
      { ...env, TWO_BOT: { getByName: () => bot } } as unknown as Env,
      {} as ExecutionContext,
    ),
    upstreamIds: () => upstreamIds,
    // Node 22 also prints its SQLite warning through console.error, so keep only the JSON lines.
    errors: () => jsonLines(errors),
    warns: () => jsonLines(warns),
  };
}

for (const route of ROUTES) {
  test(`${route.path} without an inbound id logs and forwards the generated id the caller receives`, async (t) => {
    const ops = await failingOps(t);
    // Neither x-request-id nor cf-ray is sent, so the Worker has to generate the ID.
    const response = await ops.send(route.path, route.headers);
    assert.equal(response.status, 504);
    const id = response.headers.get("x-request-id") ?? "";
    assert.ok(isRequestId(id), `response id ${id}`);
    assert.equal(await response.text(), `${route.body}Ref: ${id}\n`);
    assert.deepEqual(ops.upstreamIds(), [id]);
    assert.deepEqual(ops.errors(), [{
      event: "ops_proxy_failed", path: route.logged, status: 504, reason: "upstream_status", upstream_status: 500, request_id: id,
    }]);
  });
}

test("/mcp get_audit without an inbound id logs and forwards the generated id the caller receives", async (t) => {
  const ops = await failingOps(t);
  const response = await ops.send("/mcp", MCP, {
    method: "POST",
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "get_audit", arguments: {} } }),
  });
  const id = response.headers.get("x-request-id") ?? "";
  assert.ok(isRequestId(id), `response id ${id}`);
  assert.deepEqual(ops.upstreamIds(), [id]);
  assert.deepEqual(ops.errors(), [{
    event: "ops_proxy_failed", path: "/ops/audit", status: 504, reason: "upstream_status", upstream_status: 500, request_id: id,
  }]);
});

test("/ops/config and /ops/kill-switch refusals without an inbound id log the generated response id", async (t) => {
  const ops = await failingOps(t);
  const config = await ops.send("/ops/config", OPS, {
    method: "PUT",
    body: JSON.stringify({ overrides: {}, expectedEpoch: 9, actor: "fixture-operator" }),
  });
  assert.equal(config.status, 409);
  const configId = config.headers.get("x-request-id") ?? "";
  assert.ok(isRequestId(configId), `config id ${configId}`);

  const kill = await ops.send("/ops/kill-switch", OPS, {
    method: "POST",
    body: JSON.stringify({
      fences: { automation: false, automod: false, publish: false, gateway_park: false },
      expectedEpoch: 9,
      actor: "fixture-operator",
    }),
  });
  assert.equal(kill.status, 409);
  const killId = kill.headers.get("x-request-id") ?? "";
  assert.ok(isRequestId(killId), `kill id ${killId}`);

  assert.deepEqual(ops.warns(), [
    { event: "ops_control_refused", reason: "epoch_conflict", request_id: configId },
    { event: "ops_control_refused", reason: "epoch_conflict", request_id: killId },
  ]);
});
