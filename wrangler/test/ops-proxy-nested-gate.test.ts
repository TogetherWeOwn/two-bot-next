import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { build } from "esbuild";

// The runtime `wrangler dev` uses. The older workerd under the direct miniflare
// dependency lets a timer left by a finished gate block every later timer.
const { Miniflare, Response: Answer, convertV4MiniflareOptions } =
  createRequire(import.meta.resolve("wrangler"))("miniflare") as typeof import("miniflare");

// Real workerd input gates. The mocked contexts in the other deadline tests run
// a gate as a plain call, so they cannot see a nested gate hold back a timer.
const DEADLINE_MS = 500;
const SETTLE_MS = 5_000;
const SCRAPE = "synthetic-scrape-token-not-a-secret-00001";
const CONTROL = "synthetic-control-token-not-a-secret-0001";
const MCP = "synthetic-mcp-token-not-a-secret-00000001";
const SIGNED = {
  "x-two-key-id": "synthetic-key", "x-two-timestamp": "1700000000",
  "x-two-nonce": "synthetic-nonce", "x-two-signature": "synthetic-signature",
};

const fixture = `
import worker, { TwoBotContainer as Bot } from "./index.ts";
const lines = [];
let built = 0, retained = 0;
for (const level of ["log", "warn", "error"]) {
  const write = console[level].bind(console);
  console[level] = (...args) => { lines.push(args.map(String).join(" ")); write(...args); };
}
const timeout = AbortSignal.timeout.bind(AbortSignal);
AbortSignal.timeout = (ms) => timeout(ms === 6000 ? ${DEADLINE_MS} : ms);
export class TwoBotContainer extends Bot {
  constructor(ctx, env) {
    built++;
    const container = {
      running: false,
      start() { this.running = true; },
      async destroy() { this.running = false; },
      async setInactivityTimeout() { retained++; },
      getTcpPort: () => ({ fetch: (input, init) => fetch(input, init) }),
    };
    Object.defineProperty(ctx, "container", { value: container });
    super(ctx, env);
  }
}
export default {
  ...worker,
  fetch(request, env, ctx) {
    if (new URL(request.url).pathname === "/fixture") return Response.json({ lines, built, retained });
    return worker.fetch(request, env, ctx);
  },
};`;

const bundled = build({
  stdin: { contents: fixture, resolveDir: new URL("../src", import.meta.url).pathname, loader: "js" },
  bundle: true, write: false, format: "esm", platform: "neutral", mainFields: ["module", "main"],
  external: ["cloudflare:*", "node:*"],
  // Only the redirect lookup reads a database, and no request here reaches it.
  plugins: [{ name: "no-database", setup(setup) {
    setup.onResolve({ filter: /^pg$/ }, () => ({ path: "pg", namespace: "empty" }));
    setup.onLoad({ filter: /.*/, namespace: "empty" }, () => ({ contents: "export class Client {} export class Pool {} export default {};" }));
  } }],
});

type Stall = "fetch" | "body" | undefined;

async function harness(t: TestContext, keepaliveSeconds = "3600") {
  const stalls = new Map<string, Stall>();
  const seen: string[] = [];
  const mf = new Miniflare(convertV4MiniflareOptions({
    modules: true,
    script: (await bundled).outputFiles[0]!.text,
    compatibilityDate: "2026-09-29",
    compatibilityFlags: ["nodejs_compat", "nodejs_compat_do_not_populate_process_env"],
    durableObjects: { TWO_BOT: { className: "TwoBotContainer", useSQLite: true } },
    bindings: {
      CF_VERSION_METADATA: { id: "deployment-A" }, METRICS_SCRAPE_TOKEN: SCRAPE, OWNERSHIP_CONTROL_TOKEN: CONTROL,
      MCP_TOKEN: MCP, DISCORD_TOKEN: "synthetic-discord-token", DATABASE_URL: "synthetic-database-value",
      GUILD_ID: "111222333444555666", BOT_PORT: "8080", KEEPALIVE_SECONDS: keepaliveSeconds,
    },
    outboundService: async (request: Request) => {
      const { pathname } = new URL(request.url);
      seen.push(pathname);
      const stall = stalls.get(pathname);
      if (stall === "fetch") return new Promise<never>(() => {});
      const headers = { "content-type": "application/json" };
      if (stall !== "body") return new Answer(pathname === "/ops/audit" ? '{"available":true,"rows":[],"truncated":false}' : '{"ready":true}\n', { headers });
      return new Answer(new ReadableStream({
        start(controller) { controller.enqueue(new TextEncoder().encode('{"re')); },
      }), { headers });
    },
  }));
  t.after(() => mf.dispose());
  let serial = 0;
  const call = async (path: string, headers: Record<string, string> = {}, body?: string) => {
    const id = `01ARZ3NDEKTSV4RRFFQ69G5F${String(++serial).padStart(2, "0")}`;
    const response = await mf.dispatchFetch(`http://worker${path}`, {
      method: body ? "POST" : "GET", body, signal: AbortSignal.timeout(SETTLE_MS),
      // One caller address per call: the read limit is ten a caller.
      headers: { authorization: `Bearer ${SCRAPE}`, "cf-connecting-ip": `192.0.2.${serial}`, ...headers, "x-request-id": id },
    });
    return { id, status: response.status, echoed: response.headers.get("x-request-id"), text: await response.text() };
  };
  const state = async () => await (await mf.dispatchFetch("http://worker/fixture")).json() as
    { lines: string[]; built: number; retained: number };
  const takeover = (expectedEpoch: number) => call("/internal/ownership", { authorization: `Bearer ${CONTROL}` },
    JSON.stringify({ action: "takeover", expectedEpoch, actor: "fixture" }));
  return { stalls, seen, call, state, takeover };
}

const READS = [
  { path: "/ops/gateway", upstream: "/ops/gateway" },
  { path: "/ops/backfill", upstream: "/ops/backfill" },
  { path: "/ops/metrics", upstream: "/metrics" },
  { path: "/ops/summary", upstream: "/ops/summary" },
  { path: "/ops/backfill/progress", upstream: "/ops/backfill/progress", headers: SIGNED },
];

test("workerd: a stalled ops fetch or body ends in a logged 504 and the same object serves the next read", async (t) => {
  const h = await harness(t);
  assert.equal((await h.takeover(0)).status, 200);
  assert.equal((await h.call("/health")).status, 200);
  for (const { path, upstream, headers } of READS) {
    for (const stall of ["fetch", "body"] as const) {
      h.stalls.set(upstream, stall);
      const stalled = await h.call(path, headers);
      assert.equal(stalled.status, 504, `${path} ${stall}`);
      assert.equal(stalled.echoed, stalled.id);
      assert.ok(stalled.text.includes(`Ref: ${stalled.id}`), stalled.text);
      const failed = (await h.state()).lines.filter((line) => line.includes(stalled.id)).map((line) => JSON.parse(line));
      assert.deepEqual(failed, [{
        event: "ops_proxy_failed", path: upstream, status: 504, reason: "timeout", request_id: stalled.id,
      }]);
      h.stalls.delete(upstream);
      assert.equal((await h.call(path, headers)).status, 200, `${path} after a stalled ${stall}`);
    }
  }
  assert.equal((await h.state()).built, 1, "the object was never reset");
});

test("workerd: public probes and the MCP audit read time out without a reset", async (t) => {
  const h = await harness(t);
  await h.takeover(0);
  assert.equal((await h.call("/health")).status, 200);
  h.stalls.set("/readyz", "fetch").set("/ops/audit", "fetch");
  assert.equal((await h.call("/readyz")).status, 500);
  const audit = () => h.call("/mcp", { authorization: `Bearer ${MCP}`, "content-type": "application/json" },
    JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "get_audit", arguments: {} } }));
  assert.match((await audit()).text, /container request failed/);
  h.stalls.clear();
  assert.equal((await h.call("/readyz")).status, 200);
  assert.doesNotMatch((await audit()).text, /container request failed/);
  assert.equal((await h.state()).built, 1);
});

test("workerd: a container that stalls while it starts still gets a 504, then finishes starting", async (t) => {
  const h = await harness(t);
  await h.takeover(0);
  h.stalls.set("/containerstarthealthcheck", "fetch").set("/", "fetch");
  const cold = await h.call("/ops/gateway");
  assert.equal(cold.status, 504);
  assert.ok(!h.seen.includes("/ops/gateway"), "an unready container gets no read");
  const { retained } = await h.state();
  h.stalls.clear();
  assert.equal((await h.call("/ops/gateway")).status, 200);
  const after = await h.state();
  assert.ok(after.retained > retained, "the cut-off launch is completed");
  assert.equal(after.built, 1);
});

test("workerd: a cold start that outlasts /health gets readiness and metrics probes without another request", async (t) => {
  const h = await harness(t, "1");
  await h.takeover(0);
  h.stalls.set("/", "fetch"); // The startup probe goes to http://containerstarthealthcheck/.
  assert.equal((await h.call("/health")).status, 500);
  assert.ok(h.seen.includes("/"));
  h.stalls.clear();

  const until = Date.now() + SETTLE_MS;
  while ((!h.seen.includes("/readyz") || !h.seen.includes("/metrics")) && Date.now() < until) {
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  assert.ok(h.seen.includes("/readyz"), "no scheduled readiness probe after startup");
  assert.ok(h.seen.includes("/metrics"), "no scheduled metrics scrape after startup");
  assert.equal((await h.state()).built, 1);
});

test("workerd: ownership control waits for a stalled read to end", async (t) => {
  const h = await harness(t);
  await h.takeover(0);
  assert.equal((await h.call("/health")).status, 200);
  h.stalls.set("/ops/gateway", "fetch");
  const read = h.call("/ops/gateway");
  while (!h.seen.includes("/ops/gateway")) await new Promise((resolve) => setTimeout(resolve, 5));
  const [stalled, stale] = await Promise.all([read, h.takeover(7)]);
  assert.equal(stalled.status, 504);
  assert.equal(stale.status, 409, "a stale epoch is still refused");
  const { lines, built } = await h.state();
  const at = (id: string) => lines.findIndex((line) => line.includes(id));
  assert.ok(at(stalled.id) >= 0 && at(stalled.id) < at(stale.id), "the change was decided after the read ended");
  assert.equal(built, 1);
});

test("workerd: keepalive survives a stalled probe and keeps its schedule", async (t) => {
  const h = await harness(t, "1");
  await h.takeover(0);
  h.stalls.set("/readyz", "fetch");
  assert.equal((await h.call("/ops/gateway")).status, 200);
  const failures = async () => (await h.state()).lines.filter((line) => line.includes("container_keepalive_probe_failed")).length;
  const until = Date.now() + 10_000;
  while (await failures() < 2 && Date.now() < until) await new Promise((resolve) => setTimeout(resolve, 100));
  assert.ok(await failures() >= 2, "the tick after a stalled probe ran");
  assert.equal((await h.state()).built, 1);
});

test("workerd: a caller that does not own the bot is refused before any container call", async (t) => {
  const h = await harness(t);
  const refused = await h.call("/ops/gateway");
  assert.equal(refused.status, 503);
  assert.match(refused.text, /not_owner/);
  assert.deepEqual(h.seen, []);
});
