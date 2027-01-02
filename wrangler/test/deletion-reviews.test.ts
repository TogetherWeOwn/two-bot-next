import { test, type TestContext } from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { TwoBotContainer, type Env } from "../src/index.ts";
import { DEPLOYMENT_HEADER, OWNER_KEY } from "../src/ownership.ts";
import { metricsBody } from "./fixtures/metrics.ts";

const ID = "deployment-A";
const CHANNEL = "123456789012345678";
const OPS_TOKEN = "synthetic-ops-control-token-0123456789";
const [A, B, C] = ["a", "b", "c"].map((digit) => `${digit.repeat(8)}-0000-4000-8000-000000000000`) as [string, string, string];

type Answer = "accepts" | "refuses" | "fails on" | "accepts, but the answer is lost" | "is down";
/** What outlives a Worker: its storage, the bot's ledger and the Discord channel. */
function world() {
  return {
    database: new DatabaseSync(":memory:"),
    values: new Map<string, unknown>([[OWNER_KEY, {
      deploymentId: ID, epoch: 1, phase: "active", actor: "fixture-operator",
      timestamp: "2026-10-01T00:00:00.000Z", oldEpoch: 0, oldDeploymentId: null,
    }]]),
    ledger: [] as [string, "missed" | "unknown"][],
    listing: "works" as "works" | "fails",
    discord: "accepts" as Answer,
    /** Somebody wrote there before. */
    channel: [{ id: "1", content: "hello" }],
    /** Without the right to read the history, Discord returns an empty list and no error. */
    history: "readable" as "readable" | "hidden",
    attempts: 0,
    now: 1_800_000_000_000,
    /** Called when a notice arrives at Discord, before the Worker hears of it. */
    onNotice: undefined as undefined | (() => void),
  };
}
type World = ReturnType<typeof world>;

/** One Worker over that world. A second one is a restart. */
async function start(t: TestContext, w: World, forwarding: "on" | "off" = "on") {
  let stopped = false;
  const stored = <T>(operation: () => T): T => {
    if (stopped) throw new Error("this Worker has stopped");
    return operation();
  };
  const logs: string[] = [];
  for (const method of ["log", "warn", "error"] as const) {
    t.mock.method(console, method, (...args: unknown[]) => { logs.push(args.map(String).join(" ")); });
  }
  t.mock.method(Date, "now", () => w.now);
  const gates: Promise<unknown>[] = [];
  const bot = new TwoBotContainer({
    id: { toString: () => "synthetic-do-id" },
    exports: { MusicOutbound: { fetch: () => { throw new Error("unexpected outbound request"); } } },
    container: { running: true, monitor: () => new Promise<void>(() => {}), setInactivityTimeout: async () => {}, interceptOutboundHttp: async () => {} },
    storage: {
      get: async (key: string) => stored(() => structuredClone(w.values.get(key))),
      put: async (key: string, value: unknown) => { stored(() => w.values.set(key, structuredClone(value))); },
      delete: async (key: string) => stored(() => w.values.delete(key)),
      kv: { get: (key: string) => w.values.get(key), put: (key: string, value: unknown) => { w.values.set(key, value); }, delete: (key: string) => w.values.delete(key) },
      sql: { exec: (query: string, ...bindings: (string | number | null)[]) => stored(() => w.database.prepare(query).all(...bindings)) },
      setAlarm: async () => {}, deleteAlarm: async () => {}, sync: async () => {},
    },
    blockConcurrencyWhile<T>(callback: () => Promise<T>) { const gate = callback(); gates.push(gate); return gate; },
  } as unknown as DurableObjectState<{}>, {
    CF_VERSION_METADATA: { id: ID }, OWNERSHIP_CONTROL_TOKEN: "synthetic-control-token-not-a-secret-12345",
    OPS_CONTROL_TOKEN: OPS_TOKEN, KEEPALIVE_SECONDS: "60", DISCORD_TOKEN: "synthetic-discord-alert-token",
    OPS_ALERT_CHANNEL_ID: CHANNEL, OPS_ALERT_FORWARDING: forwarding,
  } as Env);
  await Promise.all(gates);
  t.mock.method(bot, "containerFetch", async (input: string | Request) => {
    const url = new URL(typeof input === "string" ? input : input.url);
    if (url.pathname === "/metrics") {
      const total = w.ledger.length;
      return new Response(metricsBody(0).replace("two_bot_retention_deletions_missed 0", `two_bot_retention_deletions_missed ${total}`));
    }
    if (url.pathname !== "/ops/deletion-reviews") return new Response(null, { status: 200 });
    if (w.listing === "fails") return new Response(null, { status: 503 });
    const after = url.searchParams.get("after") ?? "";
    return Response.json([...w.ledger].sort().filter(([id]) => id > after).slice(0, 500));
  });
  t.mock.method(globalThis, "fetch", async (url: URL, init: RequestInit) => {
    assert.equal(url.pathname, `/api/v10/channels/${CHANNEL}/messages`);
    if (w.discord === "is down") throw new Error("synthetic transport failure");
    if (init.method !== "POST") {
      if (w.history === "hidden") return Response.json([]);
      const [after, limit] = [url.searchParams.get("after"), Number(url.searchParams.get("limit"))];
      // The first ones after an ID, or else the last ones. Discord puts the newest first.
      const page = after === null ? w.channel.slice(-limit)
        : w.channel.filter((message) => BigInt(message.id) > BigInt(after)).slice(0, limit);
      return Response.json(page.reverse());
    }
    w.attempts++;
    if (w.discord === "refuses") return new Response(null, { status: 429 });
    if (w.discord === "fails on") return new Response(null, { status: 500 });
    const id = (BigInt(w.now - 1_420_070_400_000) << 22n) + BigInt(w.channel.length);
    w.channel.push({ id: String(id), content: JSON.parse(init.body as string).content });
    w.onNotice?.();
    if (w.discord === "accepts, but the answer is lost") throw new Error("synthetic lost answer");
    return new Response(null, { status: 200 });
  });
  const reviews = async (init: RequestInit = {}) => bot.fetch(new Request("https://ops.invalid/ops/deletion-reviews", {
    ...init, headers: { authorization: `Bearer ${OPS_TOKEN}`, [DEPLOYMENT_HEADER]: ID },
  }));
  return {
    logs,
    stop: () => { stopped = true; },
    async turn() {
      w.now += 60_000;
      await bot.onStart();
      const [pending] = await bot.listSchedules<{ startedAt: number }>("keepalive");
      await bot.keepalive(pending!.payload as never, pending);
    },
    async open() {
      const answer = await reviews();
      assert.equal(answer.status, 200);
      const { reviews: all } = await answer.json() as { reviews: Record<string, unknown>[] };
      return all;
    },
    close: async (id: string) => (await reviews({ method: "POST", body: JSON.stringify({ id, actor: "fixture-reviewer" }) })).status,
  };
}

/** Other people write `count` messages at this moment. */
function chatter(w: World, count: number) {
  const first = BigInt(w.now - 1_420_070_400_000) << 22n;
  for (let i = 0; i < count; i++) w.channel.push({ id: String(first + BigInt(i)), content: "other" });
}

const told = (w: World) => [A, B, C].map((id) => w.channel.filter((message) => message.content.includes(id)).length);

for (const answer of ["refuses", "fails on", "is down", "accepts, but the answer is lost"] as const) {
  test(`a notice survives a send that Discord ${answer}, and arrives once`, async (t) => {
    const w = world();
    const worker = await start(t, w);
    w.ledger = [[A, "missed"]];
    w.discord = answer;
    await worker.turn();
    w.discord = "accepts";
    for (let i = 0; i < 3; i++) await worker.turn();
    assert.deepEqual(told(w), [1, 0, 0]);
    assert.match(w.channel.find((message) => message.content.includes(A))!.content, /ALERT retention_deletion_missed:.*#alert-retention-deletion-missed/);
    assert.deepEqual(await worker.open(), [{ id: A, state: "missed", inDatabase: true, notice: "sent", reviewedAt: null }]);
  });
}

for (const [when, stopped] of [["before the send", "is down"], ["after Discord has the notice", "accepts"]] as const) {
  test(`a Worker that stops ${when} leaves one notice after its restart`, async (t) => {
    const w = world();
    const worker = await start(t, w);
    w.ledger = [[A, "unknown"]];
    w.discord = stopped;
    w.onNotice = worker.stop;
    await worker.turn().catch(() => {});
    w.onNotice = undefined;
    w.discord = "accepts";
    const next = await start(t, w);
    for (let i = 0; i < 3; i++) await next.turn();
    assert.deepEqual(told(w), [1, 0, 0]);
    assert.deepEqual(await next.open(), [{ id: A, state: "unknown", inDatabase: true, notice: "sent", reviewedAt: null }]);
  });
}

test("a restore with other breaches and the same total hides neither the new nor the lost one", async (t) => {
  const w = world();
  const worker = await start(t, w);
  w.ledger = [[A, "missed"]];
  await worker.turn();
  w.ledger = [[B, "missed"]];
  await worker.turn();
  assert.deepEqual(told(w), [1, 1, 0]);
  assert.deepEqual(await worker.open(), [
    { id: A, state: "missed", inDatabase: false, notice: "sent", reviewedAt: null },
    { id: B, state: "missed", inDatabase: true, notice: "sent", reviewedAt: null },
  ]);
});

test("a restore brings back no review that a person has closed", async (t) => {
  const w = world();
  let worker = await start(t, w);
  w.ledger = [[A, "missed"], [B, "unknown"]];
  await worker.turn();
  assert.equal(await worker.close(A), 200);
  const closed = new Date(w.now).toISOString();
  assert.equal(await worker.close(C), 404, "nothing to close");
  w.now += 5_000;
  assert.equal(await worker.close(A), 200, "a repeat changes nothing");
  // The bot is away for the restore. The older database has both again, and one more.
  w.listing = "fails";
  await worker.turn();
  w.listing = "works";
  w.ledger = [[A, "missed"], [B, "unknown"], [C, "missed"]];
  worker = await start(t, w);
  for (let i = 0; i < 2; i++) await worker.turn();
  assert.deepEqual(told(w), [1, 1, 1]);
  assert.deepEqual((await worker.open()).map(({ id, reviewedAt }) => [id, reviewedAt]), [[A, closed], [B, null], [C, null]]);
  // A closed one goes when its request has left the database. An open one never does.
  w.ledger = [];
  await worker.turn();
  assert.deepEqual((await worker.open()).map(({ id }) => id), [B, C]);
});

test("with forwarding off every breach stays open, and each is told once after it is turned on", async (t) => {
  const w = world();
  let worker = await start(t, w, "off");
  w.ledger = [[A, "missed"], [B, "missed"]];
  for (let i = 0; i < 3; i++) await worker.turn();
  assert.equal(w.attempts, 0);
  assert.deepEqual((await worker.open()).map(({ id, notice }) => [id, notice]), [[A, "none"], [B, "none"]]);
  const logged = worker.logs.filter((line) => line.includes('"metrics_alert"'));
  assert.deepEqual([A, B].map((id) => logged.filter((line) => line.includes(id)).length), [1, 1]);
  worker = await start(t, w, "on");
  for (let i = 0; i < 2; i++) await worker.turn();
  assert.deepEqual(told(w), [1, 1, 0]);
});

test("a refused notice needs no look at the channel", async (t) => {
  const w = world();
  const worker = await start(t, w);
  const discord = globalThis.fetch;
  t.mock.method(globalThis, "fetch", async (url: URL, init: RequestInit) =>
    init.method === "POST" ? discord(url, init) : new Response(null, { status: 403 }));
  w.ledger = [[A, "missed"]];
  w.discord = "refuses";
  await worker.turn();
  assert.deepEqual((await worker.open()).map(({ notice }) => notice), ["none"]);
  w.discord = "accepts";
  await worker.turn();
  assert.deepEqual(told(w), [1, 0, 0]);
});

test("one notice of unknown fate does not hold up another", async (t) => {
  const w = world();
  const worker = await start(t, w);
  w.ledger = [[A, "missed"]];
  w.discord = "is down";
  await worker.turn();
  w.ledger = [[A, "missed"], [B, "missed"]];
  const post = globalThis.fetch;
  t.mock.method(globalThis, "fetch", async (url: URL, init: RequestInit) =>
    init.method === "POST" ? post(url, init) : new Response(null, { status: 403 }));
  w.discord = "accepts";
  await worker.turn();
  assert.deepEqual(told(w), [0, 1, 0], "nobody can tell yet whether the first one arrived");
  assert.deepEqual((await worker.open()).map(({ id, notice }) => [id, notice]), [[A, "uncertain"], [B, "sent"]]);
  assert.ok(worker.logs.includes('{"event":"deletion_notices_uncertain","count":1}'));
});

test("a list that cannot be read is itself an alert, and nothing in it is dropped", async (t) => {
  const w = world();
  const worker = await start(t, w);
  w.ledger = [[A, "missed"]];
  await worker.turn();
  w.listing = "fails";
  w.ledger = [[B, "missed"]];
  const alerts = () => w.channel.filter((message) => message.content.includes("retention_deletion_reviews_unread")).map((message) => message.content.split(" ")[1]);
  for (let i = 0; i < 2; i++) await worker.turn();
  assert.deepEqual(alerts(), []);
  for (let i = 0; i < 3; i++) await worker.turn();
  assert.deepEqual(alerts(), ["ALERT"]);
  assert.deepEqual((await worker.open()).map(({ id }) => id), [A]);
  w.listing = "works";
  await worker.turn();
  assert.deepEqual(alerts(), ["ALERT", "RESOLVED"]);
  assert.deepEqual((await worker.open()).map(({ id }) => id), [A, B]);
});

test("a ledger of more than one page is read to its end", async (t) => {
  const w = world();
  const worker = await start(t, w, "off");
  w.ledger = Array.from({ length: 1001 }, (_, i) => [`${String(i).padStart(8, "0")}-0000-4000-8000-000000000000`, "unknown"]);
  await worker.turn();
  assert.equal((await worker.open()).length, 1001);
});

test("many breaches at once share a few notices, and each is named", async (t) => {
  const w = world();
  const worker = await start(t, w);
  w.ledger = Array.from({ length: 45 }, (_, i) => [`${String(i).padStart(8, "0")}-0000-4000-8000-000000000000`, "missed"]);
  for (let i = 0; i < 3; i++) await worker.turn();
  assert.equal(w.attempts, 3);
  assert.ok(w.channel.every(({ content }) => content.length <= 2000));
  for (const [id] of w.ledger) assert.equal(w.channel.filter(({ content }) => content.includes(id)).length, 1);
});

test("a busy channel does not hide what became of a notice", async (t) => {
  const w = world();
  const worker = await start(t, w);
  w.ledger = [[A, "missed"]];
  w.discord = "is down";
  await worker.turn();
  w.now += 3_600_000;
  chatter(w, 150);
  w.discord = "accepts";
  await worker.turn();
  assert.deepEqual(told(w), [1, 0, 0]);
});

for (const [fate, answer] of [["was lost", "is down"], ["has arrived", "accepts, but the answer is lost"]] as const) {
  test(`a page full of other messages right before a notice that ${fate} is read past`, async (t) => {
    const w = world();
    const worker = await start(t, w);
    w.now += 30_000;
    chatter(w, 250);
    w.now -= 30_000;
    w.ledger = [[A, "missed"]];
    w.discord = answer;
    await worker.turn();
    w.discord = "accepts";
    for (let i = 0; i < 4; i++) await worker.turn();
    assert.deepEqual(told(w), [1, 0, 0]);
    assert.deepEqual((await worker.open()).map(({ notice }) => notice), ["sent"]);
  });
}

test("a channel that hides its history does not make the Worker repeat itself", async (t) => {
  const w = world();
  const worker = await start(t, w);
  w.history = "hidden";
  w.ledger = [[A, "missed"]];
  w.discord = "accepts, but the answer is lost";
  await worker.turn();
  w.discord = "accepts";
  w.ledger = [[A, "missed"], [B, "missed"]];
  for (let i = 0; i < 3; i++) await worker.turn();
  assert.deepEqual(told(w), [1, 1, 0]);
  assert.deepEqual((await worker.open()).map(({ id, notice }) => [id, notice]), [[A, "uncertain"], [B, "sent"]]);
  w.history = "readable";
  await worker.turn();
  assert.deepEqual(told(w), [1, 1, 0]);
  assert.deepEqual((await worker.open()).map(({ notice }) => notice), ["sent", "sent"]);
});

test("a review is closed by its ID and an actor", async (t) => {
  const w = world();
  const worker = await start(t, w);
  w.ledger = [[A, "missed"]];
  await worker.turn();
  assert.equal(await worker.close("not an id"), 400);
  assert.equal(await worker.close(A), 200);
});
