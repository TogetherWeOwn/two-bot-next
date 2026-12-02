import assert from "node:assert/strict";
import { test } from "node:test";
import { MUSIC_HOST } from "../src/music-bridge.ts";
import { MusicBot } from "../src/music/bot.ts";

const GUILD = "100000000000000001";
const A = "200000000000000001";

function bot(session?: object, running = true, fence?: number) {
  const values = new Map<string, unknown>(Object.entries({ session, fence }).filter(([, value]) => value !== undefined));
  const calls: string[] = [];
  const runtime = { running };
  const env = { MUSIC_BOT_TOKEN_1: "token-1", MUSIC_BOT_TOKEN_2: "token-2", GUILD_MUSIC: { getByName: (name: string) => ({
    renew: async (identity: number, epoch: number) => (calls.push(`renew ${name} ${identity} ${epoch}`), epoch === 3),
    release: async (identity: number, epoch: number) => { calls.push(`release ${name} ${identity} ${epoch}`); },
  }) } };
  const put = async (key: string | Record<string, unknown>, value?: unknown) => {
    for (const [k, v] of Object.entries(typeof key === "string" ? { [key]: value } : key)) values.set(k, v);
  };
  const instance = Object.assign(Object.create(MusicBot.prototype), {
    env, ctx: { container: runtime, storage: { get: async (key: string) => values.get(key), put, delete: async (key: string) => values.delete(key) } },
    destroy: async () => { calls.push("destroy"); runtime.running = false; },
    renewActivityTimeout: () => calls.push("activity"),
    startAndWaitForPorts: async (options: unknown) => { calls.push(JSON.stringify(options)); runtime.running = true; },
  }) as MusicBot;
  return { instance, calls, values, runtime };
}

const SESSION = { guild: GUILD, channel: A, identity: 1, epoch: 3, phase: "running" };

test("heartbeats renew the lease and inactivity timer; only the current epoch can stop its process", async () => {
  const live = bot(SESSION);
  assert.equal(await live.instance.heartbeat(3), true);
  assert.deepEqual(live.calls, [`renew ${GUILD} 1 3`, "activity"]);
  const replaced = bot(SESSION);
  assert.equal(await replaced.instance.heartbeat(2), false); // a queued beat from the retired epoch
  assert.deepEqual(replaced.calls, []);
  const expired = bot({ ...SESSION, epoch: 4 });
  assert.equal(await expired.instance.heartbeat(4), false);
  assert.deepEqual(expired.calls, [`renew ${GUILD} 1 4`, "destroy"]);

  const handler = MusicBot.outboundByHost![MUSIC_HOST]!;
  const beats: number[] = [];
  const env = { MUSIC_BOT: { idFromString: (id: string) => id, get: (id: string) => ({
    heartbeat: async (epoch: number) => (assert.equal(id, "container-1"), beats.push(epoch), true),
  }) } };
  const beat = (epoch: string) => handler(new Request("http://music.internal/heartbeat", { method: "POST", headers: { "x-music-epoch": epoch } }),
    env, { containerId: "container-1", className: "MusicBot", params: undefined });
  for (const epoch of ["", "0", "1e3", "-1", "99999999999999999"]) assert.equal((await beat(epoch)).status, 400);
  assert.equal((await beat("3")).status, 204);
  assert.deepEqual([beats, Object.keys(MusicBot.outboundByHost!)], [[3], [MUSIC_HOST]]);
});

test("stops are confirmed and fenced, and only the running process's exit ends its lease", async () => {
  const running = bot(SESSION);
  assert.equal(await running.instance.stopAndConfirm(3), true);
  assert.deepEqual([running.calls, running.values.has("session"), running.values.get("fence")], [["destroy"], false, 3]);
  await assert.rejects(running.instance.launch({ ...SESSION, epoch: 3 }), /stale epoch/); // a delayed launch of the stopped epoch
  assert.equal(await bot({ ...SESSION, epoch: 5 }).instance.stopAndConfirm(3), false);
  const stuck = bot(SESSION);
  stuck.instance.destroy = async () => {};
  assert.equal(await stuck.instance.stopAndConfirm(3), false);

  const crashed = bot(SESSION, false);
  await crashed.instance.onStop({ exitCode: 1, reason: "exit" });
  await crashed.instance.onStop({ exitCode: 1, reason: "exit" });
  assert.deepEqual(crashed.calls, [`release ${GUILD} 1 3`]);

  const fresh = bot(undefined, false, 3);
  fresh.instance.startAndWaitForPorts = async (options: unknown) => {
    await fresh.instance.onStop({ exitCode: 0, reason: "exit" }); // the previous process's late exit event
    fresh.calls.push(JSON.stringify(options));
    fresh.runtime.running = true;
  };
  await fresh.instance.launch({ ...SESSION, epoch: 4 });
  const [options] = fresh.calls.map((call) => JSON.parse(call));
  assert.equal(options.startOptions.envVars.MUSIC_DISCORD_TOKEN, "token-1");
  assert.ok(!JSON.stringify(options).includes("token-2"));
  assert.deepEqual(fresh.values.get("session"), { ...SESSION, epoch: 4, phase: "running" });

  const failed = bot(undefined, false, 4);
  failed.instance.startAndWaitForPorts = async () => { throw Error("start failed"); };
  await assert.rejects(failed.instance.launch({ ...SESSION, epoch: 5 }), /start failed/);
  assert.deepEqual([failed.calls, failed.values.has("session")], [[`release ${GUILD} 1 5`], false]);
});
