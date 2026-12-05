import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { GuildMusic, LEASE_MS, type MusicEnv } from "../src/music/guild.ts";

const GUILD = "100000000000000001";
const [A, B, C] = ["200000000000000001", "200000000000000002", "200000000000000003"];
type Stop = (epoch: number) => Promise<boolean>;

function guild(t: TestContext, pool: string, stop: Stop = async () => true, db = new DatabaseSync(":memory:")) {
  t.after(() => db.isOpen && db.close());
  const stops: number[] = [];
  const state = { alarm: null as number | null };
  const storage = {
    sql: { exec: (query: string, ...args: (string | number | null)[]) => {
      const rows = db.prepare(query).all(...args);
      return { toArray: () => rows, one: () => rows[0] };
    } },
    getAlarm: async () => state.alarm,
    setAlarm: async (at: number) => { state.alarm = at; },
  };
  const env = { MUSIC_POOL_SIZE: pool, MUSIC_GUILD_ID: GUILD, GUILD_MUSIC: { idFromName: (name: string) => ({ name }) }, MUSIC_BOT: { getByName: (name: string) => ({
    stopAndConfirm: (epoch: number) => (stops.push(Number(name.split(":")[1]) * 100 + epoch), stop(epoch)),
  }) } } as unknown as MusicEnv;
  const id = { equals: (other: { name: string }) => other.name === GUILD };
  const music = new GuildMusic({ storage, id } as unknown as DurableObjectState, env);
  // The runtime clears a fired alarm before calling alarm().
  const fire = () => { state.alarm = null; return music.alarm(); };
  return { music, state, stops, db, fire };
}

function clock(t: TestContext) {
  const time = { now: 1_000_000 };
  t.mock.method(Date, "now", () => time.now);
  return time;
}

test("autoplay keeps the live epoch and switch revision fenced across an object reset", async (t) => {
  const time = clock(t);
  const { music, db } = guild(t, "1");
  await music.lease(GUILD, A);
  const attempt = "ab".repeat(16);
  await music.updateSettings(GUILD, { autoplay_mode: "radio" });
  const revision = music.autoplayRevision(1, 1)!;
  assert.equal(music.autoplayRevision(1, 2), null);
  assert.equal(music.admitAutoplay(GUILD, 1, 2, revision, attempt), null);
  assert.equal(music.admitAutoplay(GUILD, 1, 1, revision, attempt), time.now + 5000);
  const restarted = guild(t, "1", undefined, db).music;
  restarted.settleAutoplay(1, 2, attempt);
  restarted.settleAutoplay(1, 1, "cd".repeat(16));
  assert.equal(restarted.admitAutoplay(GUILD, 1, 1, revision, "cd".repeat(16)), null);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const disable = restarted.updateSettings(GUILD, { autoplay_mode: "similar" });
  assert.equal(restarted.autoplayRevision(1, 1), revision);
  time.now += 5000;
  t.mock.timers.tick(5000);
  assert.equal((await disable).autoplay_mode, "similar");
  assert.equal(restarted.autoplayRevision(1, 1), null);
  assert.equal(restarted.admitAutoplay(GUILD, 1, 1, revision, attempt), null);
  await restarted.updateSettings(GUILD, { autoplay_mode: "radio" });
  assert.equal(restarted.admitAutoplay(GUILD, 1, 1, revision, attempt), null);
  const enabled = restarted.autoplayRevision(1, 1)!;
  assert.ok(restarted.admitAutoplay(GUILD, 1, 1, enabled, attempt));
  restarted.settleAutoplay(1, 1, attempt);
  assert.ok(restarted.admitAutoplay(GUILD, 1, 1, enabled, "cd".repeat(16)));
});

test("leases pick the channel's identity, then a free one, and name busy channels", async (t) => {
  assert.deepEqual(await guild(t, "0").music.lease(GUILD, A), { busy: [] });
  assert.deepEqual(await guild(t, "9").music.lease(GUILD, A), { busy: [] });
  const { music, state } = guild(t, "2");
  assert.deepEqual(await music.lease(GUILD, A), { identity: 1, epoch: 1 });
  assert.deepEqual(await music.lease(GUILD, A), { identity: 1, epoch: 1 });
  assert.deepEqual(await music.lease(GUILD, B), { identity: 2, epoch: 1 });
  assert.deepEqual(await music.lease(GUILD, C), { busy: [A, B] });
  assert.ok(state.alarm);
  await assert.rejects(music.lease("100000000000000002", C), /invalid guild/);
  await assert.rejects(music.lease(GUILD, "1 OR 1=1"), /invalid channel/);
  assert.equal(await music.renew(1, 2), false);
  assert.equal(await music.renew(1, 1), true);
  await music.release(1, 1);
  assert.equal(await music.renew(1, 1), false);
  assert.deepEqual(await music.lease(GUILD, C), { identity: 1, epoch: 2 });
});

test("an expired identity is reassigned only after confirmed exit, and renewals never postpone the retry", async (t) => {
  const time = clock(t);
  let confirm = false;
  const { music, stops, state, fire } = guild(t, "2", async () => confirm);
  assert.deepEqual(await music.lease(GUILD, A), { identity: 1, epoch: 1 });
  time.now += 1000;
  assert.deepEqual(await music.lease(GUILD, B), { identity: 2, epoch: 1 });
  time.now += LEASE_MS - 1000;
  assert.equal(await music.renew(1, 1), false); // missed heartbeats: the old container is stale
  assert.equal(await music.renew(2, 1), true);
  assert.deepEqual(await music.lease(GUILD, C), { busy: [A, B] }); // A's channel stays held until exit
  await fire();
  assert.deepEqual(await music.lease(GUILD, C), { busy: [A, B] }); // retries are paced for every caller
  assert.equal(state.alarm, time.now + 60_000); // an unconfirmed stop retries each minute
  time.now += 30_000;
  assert.equal(await music.renew(2, 1), true);
  assert.equal(state.alarm, time.now + 30_000); // a healthy heartbeat keeps the earlier retry
  time.now += 30_000;
  confirm = true;
  assert.deepEqual(await music.lease(GUILD, C), { identity: 1, epoch: 2 });
  assert.deepEqual(stops, [101, 101]);
  assert.equal(await music.renew(1, 1), false);
});

test("concurrent leases share neither a pending identity nor split one channel", async (t) => {
  const time = clock(t);
  let finish!: (value: boolean) => void;
  const { music } = guild(t, "1", () => new Promise((resolve) => { finish = resolve; }));
  await music.lease(GUILD, A);
  time.now += LEASE_MS;
  const first = music.lease(GUILD, B);
  assert.deepEqual(await music.lease(GUILD, C), { busy: [A] });
  finish(true);
  assert.deepEqual(await first, { identity: 1, epoch: 2 });

  const two = guild(t, "2", () => new Promise((resolve) => setTimeout(() => resolve(true), 5)));
  await two.music.lease(GUILD, A);
  await two.music.lease(GUILD, B);
  time.now += LEASE_MS;
  const [x, y] = await Promise.all([two.music.lease(GUILD, C), two.music.lease(GUILD, C)]);
  assert.deepEqual([x, y], [{ identity: 1, epoch: 2 }, { identity: 1, epoch: 2 }]);

  // An expired channel reuses its own identity after exit, never a spare one.
  let exit = false;
  const spare = guild(t, "2", async () => exit);
  await spare.music.lease(GUILD, A);
  time.now += LEASE_MS;
  assert.deepEqual(await spare.music.lease(GUILD, A), { busy: [A] });
  time.now += 60_000;
  exit = true;
  assert.deepEqual(await spare.music.lease(GUILD, A), { identity: 1, epoch: 2 });
});

test("a stop claim abandoned by a reset is retried", async (t) => {
  const time = clock(t);
  const db = new DatabaseSync(":memory:");
  let answer!: (stopped: boolean) => void;
  const lost = guild(t, "1", () => new Promise((resolve) => { answer = resolve; }), db);
  await lost.music.lease(GUILD, A);
  time.now += LEASE_MS;
  const abandoned = lost.music.lease(GUILD, B); // the object resets while awaiting the stop
  const restarted = guild(t, "1", async () => true, db);
  await restarted.fire();
  assert.deepEqual([restarted.stops, restarted.state.alarm], [[], time.now + 2 * 60_000]); // armed while pending
  time.now += 2 * 60_000;
  await restarted.fire();
  assert.deepEqual([restarted.stops, await restarted.music.lease(GUILD, B)], [[101], { identity: 1, epoch: 2 }]);
  answer(false); // the lost call settles late and must not clear the newer state
  assert.deepEqual(await abandoned, { identity: 1, epoch: 2 });
});

test("a failed stop tries the next expired identity", async (t) => {
  const time = clock(t);
  const stuck = new Set([1]);
  const { music, stops } = guild(t, "2", async (epoch) => !stuck.has(epoch));
  await music.lease(GUILD, A); // identity 1, epoch 1
  await music.release(1, 1);
  await music.lease(GUILD, A); // identity 1, epoch 2
  await music.lease(GUILD, B); // identity 2, epoch 1
  time.now += LEASE_MS;
  stuck.add(2);
  stuck.delete(1);
  assert.deepEqual(await music.lease(GUILD, C), { identity: 2, epoch: 2 }); // identity 1 stays held, identity 2 exits
  assert.deepEqual(stops, [102, 201]);
});

test("a shrunk pool still holds its old channels, a failed lease stop arms its retry, and one allocator serves the guild", async (t) => {
  const time = clock(t);
  const { music, stops } = guild(t, "2");
  const internals = music as unknown as { env: MusicEnv; ctx: { id: { equals(other: unknown): boolean } } };
  await music.lease(GUILD, A);
  await music.lease(GUILD, B);
  internals.env.MUSIC_POOL_SIZE = "1";
  assert.deepEqual(await music.lease(GUILD, B), { busy: [A, B] }); // identity 2 drains
  assert.equal(await music.renew(2, 1), false);
  assert.deepEqual(await music.lease(GUILD, C), { busy: [A, B] });
  time.now += LEASE_MS;
  assert.deepEqual(await music.lease(GUILD, B), { identity: 1, epoch: 2 }); // identity 2 is reaped, never reassigned
  assert.deepEqual(stops, [201, 101]);

  let exit = false;
  const failing = guild(t, "1", async () => exit);
  await failing.music.lease(GUILD, A);
  time.now += LEASE_MS;
  failing.state.alarm = null; // the expiry alarm already fired
  assert.deepEqual(await failing.music.lease(GUILD, C), { busy: [A] });
  assert.equal(failing.state.alarm, time.now + 60_000);

  internals.ctx.id = { equals: () => false }; // a second, differently named allocator
  await assert.rejects(music.lease(GUILD, C), /invalid guild/);
});
