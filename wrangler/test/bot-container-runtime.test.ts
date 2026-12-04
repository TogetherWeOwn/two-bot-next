import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { BotContainerRuntime, type ContainerTask } from "../src/bot-container-runtime.ts";

class Fixture extends BotContainerRuntime<unknown> {
  defaultPort = 8080;
  envVars = {};
  tasks: ContainerTask[] = [];
  protected async configureContainer() {}
  protected async onStart() {}
  protected onStop() {}
  protected onError() {}
  protected async runContainerTask(task: ContainerTask) { this.tasks.push(task); }
  async retain() { await this.retainRunningContainer(); }
}

function harness(t: TestContext) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const values = new Map<string, unknown>();
  const state = { alarm: null as number | null, failArming: false, placements: 0, timeout: 0 };
  const container = {
    running: false,
    start() {
      state.placements++;
      if (state.placements === 1) throw new Error("there is no container instance that can be provided");
      this.running = true;
    },
    getTcpPort: () => ({ fetch: async () => new Response(null, { status: 204 }) }),
    async setInactivityTimeout(ms: number) { state.timeout = ms; },
  };
  const ctx = { container, storage: {
    get: async (key: string) => values.get(key),
    put: async (key: string, value: unknown) => { values.set(key, value); },
    sql: { exec: (query: string, ...args: string[]) => db.prepare(query).all(...args) },
    setAlarm: async (when: number) => {
      if (state.failArming) throw new Error("schedule write failed");
      state.alarm = when;
    },
    deleteAlarm: async () => { state.alarm = null; },
  } } as unknown as DurableObjectState;
  return { open: () => new Fixture(ctx, {}), state };
}

test("native allocation retries and reuses a running container", async t => {
  const { open, state } = harness(t);
  const bot = open();
  await Promise.all([bot.start(undefined, { waitInterval: 1 }), bot.start()]);
  assert.equal(state.placements, 2);
  assert.equal((await bot.getState()).status, "running");
  assert.equal(state.timeout, 30 * 60_000);
  state.timeout = 0;
  const resumed = open();
  await resumed.retain();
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
  await resumed.alarm();
  assert.deepEqual(resumed.tasks.map(task => task.id), [previous.taskId]);
  assert.equal(state.alarm, null);
});
