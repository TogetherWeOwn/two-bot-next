import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { BotContainerRuntime, type ContainerTask } from "../src/bot-container-runtime.ts";

class Fixture extends BotContainerRuntime<unknown> {
  defaultPort = 8080;
  envVars = {};
  tasks: ContainerTask[] = [];
  failTask = false;
  protected async configureContainer() {}
  protected async onStart() {}
  protected onStop() {}
  protected onError() {}
  protected async runContainerTask(task: ContainerTask) {
    if (this.failTask) throw new Error("scheduled callback failed");
    this.tasks.push(task);
  }
  protected async recoverContainerAlarms() { await this.retainRunningContainer(); }
}

function harness(t: TestContext) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const values = new Map<string, unknown>();
  const state = { alarm: null as number | null, failArming: false, failWrites: false, placements: 0, timeout: 0 };
  const container = {
    running: false,
    start() {
      state.placements++;
      this.running = true;
    },
    getTcpPort() {
      return { fetch: async () => {
        if (state.placements !== 1) return new Response(null, { status: 204 });
        this.running = false;
        throw new Error("there is no container instance that can be provided");
      } };
    },
    async setInactivityTimeout(ms: number) { state.timeout = ms; },
  };
  const ctx = { container, storage: {
    get: async (key: string) => values.get(key),
    put: async (key: string, value: unknown) => {
      if (state.failWrites) throw new Error("storage unavailable");
      values.set(key, value);
    },
    sql: { exec: (query: string, ...args: string[]) => db.prepare(query).all(...args) },
    setAlarm: async (when: number) => {
      if (state.failArming) throw new Error("schedule write failed");
      state.alarm = when;
    },
    deleteAlarm: async () => { state.alarm = null; },
  } } as unknown as DurableObjectState;
  return { open: () => new Fixture(ctx, {}), state, container };
}

test("a live caller retries when a caller sharing startup aborts", async t => {
  const { open, state, container } = harness(t);
  const cancelled = new AbortController();
  const start = container.start.bind(container);
  t.mock.method(container, "start", () => {
    start();
    if (state.placements !== 1) return;
    container.running = false;
    cancelled.abort();
  });
  const bot = open();
  await Promise.all([assert.rejects(bot.start(undefined, { signal: cancelled.signal })), bot.start()]);
  assert.equal(state.placements, 2);
  assert.equal((await bot.getState()).status, "running");
});

test("native allocation retries and reuses a running container", async t => {
  const { open, state } = harness(t);
  const bot = open();
  await Promise.all([bot.start(undefined, { waitInterval: 1 }), bot.start()]);
  assert.equal(state.placements, 2);
  assert.equal((await bot.getState()).status, "running");
  assert.equal(state.timeout, 30 * 60_000);
  state.timeout = 0;
  const resumed = open();
  await resumed.alarm();
  await resumed.start();
  assert.equal(state.placements, 2);
  assert.equal(state.timeout, 30 * 60_000);
});

test("a failed replacement keeps the previous alarm and its task", async t => {
  t.mock.timers.enable({ apis: ["Date"], now: 1_800_000_000_000 });
  const { open, state } = harness(t);
  const bot = open();
  const previous = await bot.schedule(60, "keepalive", { epoch: 1 });
  state.failArming = true;
  await assert.rejects(bot.schedule(120, "keepalive", { epoch: 2 }, true));
  assert.equal(state.alarm, previous.time * 1000);
  state.failArming = false;
  const resumed = open();
  assert.deepEqual(await resumed.listSchedules("keepalive"), [previous]);
  t.mock.timers.tick(60_000);
  resumed.failTask = true;
  await assert.rejects(resumed.alarm(), /container alarm task failed/);
  await resumed.alarm({ scheduledTime: Date.now(), isRetry: true, retryCount: 3 });
  assert.equal(state.alarm, Date.now() + 15_000);
  assert.deepEqual(await resumed.listSchedules("keepalive"), [previous]);
  resumed.failTask = false;
  t.mock.timers.tick(15_000);
  await resumed.alarm();
  assert.deepEqual(resumed.tasks.map(task => task.id), [previous.taskId]);
  assert.equal(state.alarm, null);
});

test("a storage outage after a confirmed native stop still reports the stop", async t => {
  const { open, state, container } = harness(t);
  const bot = open();
  container.running = true;
  Object.assign(container, { async destroy() { container.running = false; } });
  state.failWrites = true;
  await bot.destroy();
  assert.equal(container.running, false);
});

test("only the metrics scrape asks the container to compress its reply", async t => {
  const { open, container } = harness(t);
  const bot = open();
  await bot.start(undefined, { waitInterval: 1 });
  const asked: Record<string, string | null> = {};
  t.mock.method(container, "getTcpPort", () => ({
    fetch: async (url: string, request?: Request) => {
      asked[new URL(url).pathname] = new Headers(request?.headers).get("accept-encoding");
      return new Response("ok");
    },
  }));
  await bot.containerFetch("http://c/metrics", { headers: { "x-kept": "1" }, signal: AbortSignal.timeout(5_000) });
  await bot.containerFetch("http://c/readyz");
  assert.equal(asked["/metrics"], "gzip");
  assert.equal(asked["/readyz"], null);
});
