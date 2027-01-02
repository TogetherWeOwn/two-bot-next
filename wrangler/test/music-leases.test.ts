import assert from "node:assert/strict";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { MusicBot } from "../src/music/bot.ts";
import { SESSION_ROUTE } from "../src/music/control.ts";
import { GuildMusic, LEASE_MS, RESUME_SETTLE_MS, RESUME_STALE_MS, type MusicEnv } from "../src/music/guild.ts";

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
    transactionSync: <T>(run: () => T) => run(),
    getAlarm: async () => state.alarm,
    setAlarm: async (at: number) => { state.alarm = at; },
    deleteAlarm: async () => { state.alarm = null; },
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
  assert.equal(await music.renew(1, 1), false);
  assert.equal(await music.renew(2, 1), true);
  assert.deepEqual(await music.lease(GUILD, C), { busy: [A, B] });
  await fire();
  assert.deepEqual(await music.lease(GUILD, C), { busy: [A, B] });
  assert.equal(state.alarm, time.now + 60_000);
  time.now += 30_000;
  assert.equal(await music.renew(2, 1), true);
  assert.equal(state.alarm, time.now + 30_000);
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
  const abandoned = lost.music.lease(GUILD, B);
  const restarted = guild(t, "1", async () => true, db);
  await restarted.fire();
  assert.deepEqual([restarted.stops, restarted.state.alarm], [[], time.now + 2 * 60_000]);
  time.now += 2 * 60_000;
  await restarted.fire();
  assert.deepEqual([restarted.stops, await restarted.music.lease(GUILD, B)], [[101], { identity: 1, epoch: 2 }]);
  answer(false);
  assert.deepEqual(await abandoned, { identity: 1, epoch: 2 });
});

test("a failed stop tries the next expired identity", async (t) => {
  const time = clock(t);
  const stuck = new Set([1]);
  const { music, stops } = guild(t, "2", async (epoch) => !stuck.has(epoch));
  await music.lease(GUILD, A);
  await music.release(1, 1);
  await music.lease(GUILD, A);
  await music.lease(GUILD, B);
  time.now += LEASE_MS;
  stuck.add(2);
  stuck.delete(1);
  assert.deepEqual(await music.lease(GUILD, C), { identity: 2, epoch: 2 });
  assert.deepEqual(stops, [102, 201]);
});

test("a shrunk pool still holds its old channels, a failed lease stop arms its retry, and one allocator serves the guild", async (t) => {
  const time = clock(t);
  const { music, stops } = guild(t, "2");
  const internals = music as unknown as { env: MusicEnv; ctx: { id: { equals(other: unknown): boolean } } };
  await music.lease(GUILD, A);
  await music.lease(GUILD, B);
  internals.env.MUSIC_POOL_SIZE = "1";
  assert.deepEqual(await music.lease(GUILD, B), { busy: [A, B] });
  assert.equal(await music.renew(2, 1), false);
  assert.deepEqual(await music.lease(GUILD, C), { busy: [A, B] });
  time.now += LEASE_MS;
  assert.deepEqual(await music.lease(GUILD, B), { identity: 1, epoch: 2 });
  assert.deepEqual(stops, [201, 101]);

  let exit = false;
  const failing = guild(t, "1", async () => exit);
  await failing.music.lease(GUILD, A);
  time.now += LEASE_MS;
  failing.state.alarm = null;
  assert.deepEqual(await failing.music.lease(GUILD, C), { busy: [A] });
  assert.equal(failing.state.alarm, time.now + 60_000);

  internals.ctx.id = { equals: () => false };
  await assert.rejects(music.lease(GUILD, C), /invalid guild/);
});

async function playing(t: TestContext) {
  const time = clock(t);
  const { music, fire, state } = guild(t, "1");
  const room = { presence: "occupied" };
  const started: number[] = [];
  const commands: [string, unknown][] = [];
  const values = new Map<string, unknown>();
  const pending: Promise<unknown>[] = [];
  const reply = { status: 204 };
  const container = {
    running: false,
    getTcpPort: () => ({ fetch: async (url: string, init: RequestInit) => {
      commands.push([url, JSON.parse(String(init.body))]);
      return new Response(null, { status: reply.status });
    } }),
  };
  const internals = music as unknown as { env: MusicEnv };
  const player = Object.assign(Object.create(MusicBot.prototype), {
    stopped: 0,
    env: { MUSIC_BOT_TOKEN_1: "token-1", GUILD_MUSIC: { getByName: () => music } },
    ctx: { container, waitUntil: (work: Promise<unknown>) => pending.push(work), storage: {
      get: async (key: string) => values.get(key),
      put: async (key: string | Record<string, unknown>, value?: unknown) => {
        for (const [k, v] of Object.entries(typeof key === "string" ? { [key]: value } : key)) values.set(k, v);
      },
      delete: async (key: string) => values.delete(key),
    } },
    destroy: async () => { container.running = false; },
    startAndWaitForPorts: async () => {
      started.push((values.get("session") as { epoch: number }).epoch);
      container.running = true;
    },
  }) as MusicBot;
  Object.assign(internals.env, {
    MUSIC_CONTROL_HMAC: "11".repeat(32),
    TWO_BOT: { fetch: async () => Response.json({ presence: room.presence }) },
    MUSIC_BOT: { getByName: () => player },
  });
  const launch = async () => player.launch({ guild: GUILD, channel: A, ...await music.lease(GUILD, A) as { identity: number; epoch: number } });
  await launch();
  /** With headers, `body` goes out as it is. */
  const send = async (body: unknown, headers?: HeadersInit) => {
    const { epoch, key } = values.get("session") as { epoch: number; key: string };
    const request = new Request("http://music.internal/resume", { method: "POST", body: headers ? body as BodyInit : JSON.stringify(body),
      ...(headers && { headers, duplex: "half" }) });
    const response = await player.checkpoint(epoch, key, request);
    await Promise.all(pending.splice(0));
    return response.status;
  };
  const later = async (ms = RESUME_SETTLE_MS) => { time.now += ms; await fire(); };
  const stop = async () => {
    const key = Buffer.from("11".repeat(32), "hex"), nonce = randomBytes(16), at = Math.floor(time.now / 1000);
    const body = JSON.stringify({ guild_id: GUILD, channel_id: A, member_id: "500000000000000001", action: "stop",
      expires_at_ms: time.now + 5_000 });
    const number = (value: number) => {
      const bytes = Buffer.alloc(8);
      bytes.writeBigUInt64BE(BigInt(value));
      return bytes;
    };
    const mac = createHmac("sha256", key).update("two-music-control-v1\x01");
    for (const field of ["POST", SESSION_ROUTE]) mac.update(number(Buffer.byteLength(field))).update(field);
    mac.update(createHash("sha256").update(body).digest()).update(number(at)).update(nonce);
    return (await music.fetch(new Request(`https://two-music.internal${SESSION_ROUTE}`, { method: "POST", body,
      headers: { "x-music-timestamp": String(at), "x-music-nonce": nonce.toString("hex"), "x-music-signature": mac.digest("hex") },
    }))).status;
  };
  const exit = async (exitCode: number) => {
    container.running = false;
    await player.onStop({ exitCode });
  };
  return { music, internals, room, started, commands, launch, send, exit, later, stop, state, time, reply };
}

const SAVE = { opened_ms: 1, paused: false, queue: { current: { recording_mbid: "first" }, position_ms: 42_000, upcoming: [] } };

test("a replaced player's queue comes back in the same channel with no member command", async (t) => {
  const { music, started, commands, send, exit, later, state, time } = await playing(t);
  assert.equal(await send(SAVE), 204);
  assert.equal(await send("replaced"), 204);
  assert.equal(state.alarm, time.now + RESUME_SETTLE_MS);
  const { sql } = music as unknown as { sql: { exec: (query: string, ...values: unknown[]) => { toArray: () => { restore: unknown }[] } } };
  sql.exec("INSERT INTO cards (marker, identity, epoch, channel, started, state, ended, restore) VALUES ('m', 1, 1, ?, 0, 'sent', 0, '[]')", A);
  await later();
  assert.equal(sql.exec("SELECT restore FROM cards").toArray()[0].restore, null);
  assert.deepEqual([started, commands], [[1, 2], [["http://music/restore", SAVE]]]);
  assert.deepEqual(await music.lease(GUILD, A), { identity: 1, epoch: 2 });
  await later(10_000);
  assert.equal(commands.length, 1, "a restored save is used once");
  await send(SAVE);
  await exit(137);
  await later();
  assert.equal(commands.length, 1, "a player that dies right after a restore is left alone");
});

test("a crashed player's queue comes back too", async (t) => {
  const { commands, send, exit, later } = await playing(t);
  await send(SAVE);
  await exit(137);
  await later();
  assert.deepEqual(commands, [["http://music/restore", SAVE]]);
});

test("a replaced queue stays gone after an ended session, a drain or with nobody listening", async (t) => {
  for (const reason of ["ended", "clean exit", "nothing queued", "empty channel", "drain", "stale"]) {
    await t.test(reason, async (t) => {
      const { internals, room, commands, send, exit, later } = await playing(t);
      await send(SAVE);
      if (reason === "ended") await send("ended");
      if (reason === "nothing queued") await send(null);
      if (reason === "empty channel") room.presence = "empty";
      if (reason === "drain") internals.env.MUSIC_POOL_SIZE = "0";
      if (reason === "stale") await later(RESUME_STALE_MS);
      await exit(reason === "clean exit" ? 0 : 137);
      await later();
      room.presence = "occupied";
      internals.env.MUSIC_POOL_SIZE = "1";
      await later(10_000);
      assert.deepEqual(commands, []);
    });
  }
});

const LIMIT = (() => {
  const session = readFileSync(new URL("../../crates/music-worker/src/session.rs", import.meta.url), "utf8");
  return Number(/const MAX_RESUME_BYTES: usize = (\d+) \* 1024;/.exec(session)?.[1]) * 1024;
})();

/** A full queue whose live hints, written in `char`, bring the save to exactly `size` bytes. */
function fullSave(size: number, char: string) {
  const songs = Array.from({ length: 101 }, (_, n) => ({
    recording_mbid: `10000000-0000-4000-8000-${String(n).padStart(12, "0")}`, duration_ms: 60_000, requester: "500000000000000001",
    priority: false, requested_at_ms: 1, live: { title: "", artist: "", release: "", art_url: "" },
  }));
  const save = { opened_ms: 1, paused: false, queue: { current: songs[0], position_ms: 42_000, upcoming: songs.slice(1), loop_mode: "off", shuffle: false } };
  let left = size - Buffer.byteLength(JSON.stringify(save));
  for (const { live } of songs) {
    for (const field of ["title", "artist", "release", "art_url"] as const) {
      const wide = Math.min(1024 / char.length, Math.floor(left / Buffer.byteLength(char)));
      live[field] = wide ? char.repeat(wide) : "x".repeat(left);
      left -= Buffer.byteLength(live[field]);
    }
  }
  assert.equal(Buffer.byteLength(JSON.stringify(save)), size);
  return save;
}

test("the save limit counts bytes, and a refused save is logged and leaves the last stored one usable", async (t) => {
  assert.ok(LIMIT > 0, "music-worker restore cap not found");
  const warnings: unknown[][] = [];
  t.mock.method(console, "warn", (...line: unknown[]) => warnings.push(line));
  const lines = () => warnings.splice(0);
  const refused = (reason: string) => [JSON.stringify({ event: "music_save_refused", reason })];
  for (const char of ["x", "歌", "🎵"]) {
    await t.test(char, async (t) => {
      const fits = fullSave(LIMIT, char), over = fullSave(LIMIT + 1, char);
      if (char !== "x") assert.ok(JSON.stringify(over).length < LIMIT / 1.5, "far under the limit in characters");
      const kept = await playing(t);
      assert.equal(await kept.send(fits), 204);
      await kept.send("replaced");
      await kept.later();
      assert.deepEqual(kept.commands, [["http://music/restore", fits]]);
      assert.deepEqual(lines(), []);

      const { commands, send, later } = await playing(t);
      await send(SAVE);
      assert.equal(await send(over), 400);
      assert.equal(await send(over), 400);
      assert.deepEqual(lines(), [refused("too_large")], "logged once while it lasts, with nothing from the save");
      await send("replaced");
      await later();
      assert.deepEqual(commands, [["http://music/restore", SAVE]]);
    });
  }
  await t.test("each reason", async (t) => {
    const { send } = await playing(t);
    const broken = () => new ReadableStream({ pull: () => { throw Error("lost"); } });
    for (const [body, reason, headers] of [
      ["{", "malformed"], ["[]", "malformed"], [new Uint8Array([0x22, 0xff, 0x22]), "malformed"], [broken(), "unreadable"],
      ["{}", "too_large", { "content-length": String(LIMIT + 1) }],
    ] as [BodyInit, string, HeadersInit?][]) {
      assert.equal(await send(SAVE), 204);
      assert.equal(await send(body, headers ?? {}), 400);
      assert.deepEqual(lines(), [refused(reason)]);
    }
  });
  await t.test("refusals in a row", async (t) => {
    const { started, commands, send, exit, later } = await playing(t);
    const refuse = async (...reasons: ("malformed" | "too_large")[]) => {
      for (const reason of reasons) assert.equal(await send(reason === "malformed" ? [] : fullSave(LIMIT + 1, "x")), 400);
      return lines().map(([line]) => JSON.parse(String(line)).reason);
    };
    assert.equal(await send(SAVE), 204);
    assert.deepEqual(await refuse("malformed", "malformed", "too_large", "too_large", "malformed"), ["malformed", "too_large", "malformed"],
      "a reason that returns is logged again, though no save was stored");
    await exit(137);
    await later();
    assert.deepEqual([started, commands], [[1, 2], [["http://music/restore", SAVE]]]);
    assert.deepEqual(await refuse("malformed", "malformed"), ["malformed"], "a new player");
    for (const accepted of [null, "ended"]) {
      assert.equal(await send(accepted), 204);
      assert.deepEqual(await refuse("malformed", "malformed"), ["malformed"], `after ${accepted}, which stores no queue`);
    }
  });
  await t.test("a body that stalls", async (t) => {
    const { commands, send, later } = await playing(t);
    assert.equal(await send(SAVE), 204);
    let stalled!: ReturnType<typeof setTimeout>, cancelled = 0;
    const body = new ReadableStream({
      start(stream) {
        stream.enqueue(new TextEncoder().encode(JSON.stringify(SAVE).slice(0, -1)));
        stalled = setTimeout(() => stream.error(Error("the read timeout did not fire")), 10_000);
      },
      cancel() { cancelled++; clearTimeout(stalled); },
    });
    const asked = performance.now();
    assert.equal(await send(body, {}), 400);
    const waited = performance.now() - asked;
    assert.ok(waited > 1_900 && waited < 9_000, `refused after ${waited} ms`);
    assert.equal(cancelled, 1);
    assert.deepEqual(lines(), [refused("unreadable")]);
    await send("replaced");
    await later();
    assert.deepEqual(commands, [["http://music/restore", SAVE]]);
  });
  for (const [age, back] of [[RESUME_STALE_MS - 1, true], [RESUME_STALE_MS, false]] as const) {
    await t.test(`last stored ${age} ms before the interruption`, async (t) => {
      const { music, commands, send, exit, later, time } = await playing(t);
      const stored = time.now;
      assert.equal(await send(SAVE), 204);
      for (const at of [60_000, 120_000, age]) {
        time.now = stored + at;
        assert.equal(await music.renew(1, 1), true);
        assert.equal(await send(fullSave(LIMIT + 1, "x")), 400);
      }
      await exit(137);
      await later();
      assert.deepEqual(commands, back ? [["http://music/restore", SAVE]] : []);
    });
  }
});

test("a save may name the older saves it holds, and only by their starts", async (t) => {
  const warn = t.mock.method(console, "warn", () => {});
  const { commands, send, later } = await playing(t);
  for (const [holds, status] of [["[]", 204], ["[1800000000000]", 204], ["7", 400], ['["7"]', 400], ["[7", 400]] as const) {
    const save = status === 204 ? SAVE : { ...SAVE, paused: true };
    assert.equal(await send(JSON.stringify(save), { "x-music-holds": holds }), status, holds);
    assert.deepEqual(warn.mock.calls.map(({ arguments: args }) => args),
      status === 204 ? [] : [[JSON.stringify({ event: "music_save_refused", reason: "malformed" })]], "logged once in a row");
  }
  await send("replaced");
  await later();
  assert.deepEqual(commands, [["http://music/restore", SAVE]], "the last stored save stays usable");
});

test("an older image after a rollback refuses the save once, and its player stays", async (t) => {
  for (const status of [400, 404]) {
    await t.test(String(status), async (t) => {
      const { music, commands, send, later, reply } = await playing(t);
      reply.status = status;
      await send(SAVE);
      await send("replaced");
      await later();
      assert.equal(commands.length, 1);
      await later(10_000);
      assert.equal(commands.length, 1, "a refused save is forgotten, never retried");
      assert.deepEqual(await music.lease(GUILD, A), { identity: 1, epoch: 2 }, "the player a member may have queued on stays");
    });
  }
});

test("a refused restore is deleted, logged and never retried, and the songs queued since survive", async (t) => {
  for (const [status, reason] of [[400, "malformed"], [404, "unsupported"]] as const) {
    await t.test(reason, async (t) => {
      const warn = t.mock.method(console, "warn", () => {});
      const { music, room, commands, launch, send, later, reply } = await playing(t);
      const next = { ...SAVE, queue: { ...SAVE.queue, current: { recording_mbid: "second" } } };
      reply.status = status;
      room.presence = "unverifiable";
      await send(SAVE);
      await send("replaced");
      await later();
      assert.deepEqual(commands, []);
      await launch();
      assert.equal(await send(next), 204, "a member queued a song before the retry");
      room.presence = "occupied";
      await later(10_000);
      assert.deepEqual(commands, [["http://music/restore", SAVE]]);
      assert.deepEqual(warn.mock.calls.map(({ arguments: args }) => args), [[JSON.stringify({ event: "music_restore_refused", reason })]]);
      await later(10_000);
      assert.equal(commands.length, 1, "a refused save is forgotten, never retried");
      assert.deepEqual(await music.lease(GUILD, A), { identity: 1, epoch: 2 }, "the player a member may have queued on stays");
      reply.status = 204;
      await send("replaced");
      await later();
      assert.deepEqual(commands.slice(1), [["http://music/restore", next]]);
    });
  }
});

test("an unverifiable channel is asked again, and a stop in the meantime cancels the restore", async (t) => {
  for (const stopped of [false, true]) {
    await t.test(stopped ? "stopped" : "kept", async (t) => {
      const { room, commands, send, later, stop } = await playing(t);
      room.presence = "unverifiable";
      await send(SAVE);
      await send("replaced");
      await later();
      assert.deepEqual(commands, []);
      room.presence = "occupied";
      if (stopped) assert.equal(await stop(), 204);
      await later(10_000);
      assert.equal(commands.length, stopped ? 0 : 1);
    });
  }
});
