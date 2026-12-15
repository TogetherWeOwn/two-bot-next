import assert from "node:assert/strict";
import { timingSafeEqual } from "node:crypto";
import { existsSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import probeWorker, { GuildMusic, MusicBot, probeEnv } from "../staging/b3-probe.ts";
import { CASES, restore, runCases } from "../staging/b3-run.mjs";

const GUILD = "100000000000000001", ROOM = "200000000000000001", OTHER = "200000000000000002";
const MEMBER = "500000000000000001", ABSENT = "500000000000000002";
const KEY = "ab".repeat(32);
const MUSIC = String((1n << 10n) | (1n << 20n) | (1n << 31n));
// An overwrite the fixture member already holds (Send Messages): every path must leave it exactly as it was.
const EXISTING = { type: 1, allow: String(1n << 11n), deny: "0" };
const IDS = [GUILD, ROOM, OTHER, MEMBER, ABSENT];
// #3423 adds permissions.ts; without it this checkout serves the baseline's music source.
const SERVED = existsSync(new URL("../src/music/permissions.ts", import.meta.url)) ? "candidate" : "baseline";
const REVISION = (process.env.B3_REVISION ?? SERVED) as "baseline" | "candidate";

/** Durable Object state over in-memory SQLite and a key-value map: enough for the pinned GuildMusic and the SDK's Container. */
function objectState(t: TestContext, name: string) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const values = new Map<string, unknown>();
  const put = async (key: string | Record<string, unknown>, value?: unknown) => {
    for (const [k, v] of Object.entries(typeof key === "string" ? { [key]: value } : key)) values.set(k, v);
  };
  const storage = {
    sql: { exec: (query: string, ...args: (string | number | null)[]) => {
      const statement = db.prepare(query);
      const rows = statement.columns().length ? statement.all(...args) : (statement.run(...args), []);
      return { toArray: () => rows, one: () => rows[0], [Symbol.iterator]: () => rows[Symbol.iterator]() };
    } },
    kv: { get: (key: string) => values.get(key), put: (key: string, value: unknown) => values.set(key, value) },
    get: async (key: string) => values.get(key), put, delete: async (key: string) => values.delete(key),
    transactionSync: <T>(run: () => T) => run(),
    getAlarm: async () => null, setAlarm: async () => {}, deleteAlarm: async () => {}, sync: async () => {},
  };
  return { storage, id: { name, toString: () => name, equals: (other: { name: string }) => other.name === name },
    blockConcurrencyWhile: async <T>(run: () => Promise<T>) => run(), waitUntil: () => {}, props: {} };
}

/** The probe Worker over a synthetic TWO Staging: one member in ROOM, one in no voice channel, and the run's overwrites. */
function staging(t: TestContext, { expires = Date.now() + 60_000, name = "TWO Staging" } = {}) {
  Object.defineProperty(crypto.subtle, "timingSafeEqual", { configurable: true, value: timingSafeEqual });
  t.after(() => Reflect.deleteProperty(crypto.subtle, "timingSafeEqual"));
  const overwrites = new Map<string, { type: number; allow: string; deny: string }>([[`${ROOM}:${MEMBER}`, EXISTING]]);
  const voice: Record<string, string | null> = { [MEMBER]: ROOM };
  const origins = new Set<string>();
  const writes: string[] = [];
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request, init: RequestInit = {}) => {
    const url = new URL(input instanceof Request ? input.url : input);
    origins.add(url.origin);
    assert.equal(url.origin, "https://discord.com", "the probe reaches only Discord");
    const path = url.pathname.replace("/api/v10", ""), method = init.method ?? "GET";
    const overwrite = /^\/channels\/(\d+)\/permissions\/(\d+)$/.exec(path);
    if (overwrite && method === "PUT") {
      writes.push("put");
      return (overwrites.set(`${overwrite[1]}:${overwrite[2]}`, JSON.parse(String(init.body))), new Response(null, { status: 204 }));
    }
    if (overwrite && method === "DELETE") {
      writes.push("delete");
      return new Response(null, { status: overwrites.delete(`${overwrite[1]}:${overwrite[2]}`) ? 204 : 404 });
    }
    const id = path.split("/").at(-1)!;
    if (path === `/guilds/${GUILD}/voice-states/${id}`) {
      return voice[id] ? Response.json({ user_id: id, channel_id: voice[id] }) : Response.json({ code: 10065 }, { status: 404 });
    }
    if (path === `/guilds/${GUILD}`) return Response.json({ id: GUILD, name, owner_id: "1", roles: [{ id: GUILD, permissions: MUSIC }] });
    if (path === `/guilds/${GUILD}/members/${id}`) return Response.json({ roles: [] });
    if (path === `/channels/${id}` && (id === ROOM || id === OTHER)) {
      const list = [...overwrites].filter(([key]) => key.startsWith(`${id}:`)).map(([key, value]) => ({ id: key.split(":")[1], ...value }));
      return Response.json({ id, guild_id: GUILD, type: 2, permission_overwrites: list });
    }
    return new Response(null, { status: 404 });
  });
  let bot: MusicBot | undefined;
  const env: Record<string, unknown> = {
    MUSIC_SMOKE_AUTH: KEY, MUSIC_SMOKE_EXPIRES_AT: String(expires), MUSIC_GUILD_ID: GUILD, MUSIC_POOL_SIZE: "1",
    MUSIC_BOT_TOKEN_1: "player-one", MUSIC_CONTROL_HMAC: "cd".repeat(32), TWO_BOT: { fetch: () => assert.fail("two-bot is never called") },
    GUILD_MUSIC: { idFromName: (id: string) => ({ name: id }), getByName: () => music },
    MUSIC_BOT: { getByName: (id: string) => (assert.equal(id, `${GUILD}:1`), bot ??= new MusicBot(objectState(t, id) as never, env as never)) },
  };
  const music = new GuildMusic(objectState(t, GUILD) as never, env as never);
  const call = (body: unknown, { key = KEY, method = "POST", path = "/b3-probe" } = {}) =>
    probeWorker.fetch(new Request(`https://two-music-staging.example${path}`, { method, headers: { authorization: `Bearer ${key}` },
      ...(method === "POST" ? { body: JSON.stringify(body) } : {}) }), env as never);
  const discord = {
    guild: async (id: string) => (await fetch(`https://discord.com/api/v10/guilds/${id}`)).json(),
    channel: async (id: string) => (await fetch(`https://discord.com/api/v10/channels/${id}`)).json(),
    put: async (room: string, member: string, { allow, deny }: { allow: string; deny: string }) => {
      const response = await fetch(`https://discord.com/api/v10/channels/${room}/permissions/${member}`,
        { method: "PUT", body: JSON.stringify({ type: 1, allow, deny }) });
      if (response.status !== 204) throw Error("overwrite refused");
    },
    remove: async (room: string, member: string) => {
      await fetch(`https://discord.com/api/v10/channels/${room}/permissions/${member}`, { method: "DELETE" });
    },
    voice: async (member: string) => voice[member] ?? null,
  };
  let saved: unknown = null;
  const journal = { read: async () => saved, write: async (state: unknown) => { saved = state; }, clear: async () => { saved = null; } };
  const probe = async (action: string, channel_id: string, member_id: string) => {
    const response = await call({ action, channel_id, member_id });
    assert.equal(response.status, 200);
    return response.json();
  };
  const fixture = { guild: GUILD, room: ROOM, other: OTHER, member: MEMBER, absent: ABSENT };
  return { env, call, probe, discord, journal, overwrites, voice, origins, writes, fixture, saved: () => saved };
}

const existing = (run: ReturnType<typeof staging>) => assert.deepEqual(run.overwrites.get(`${ROOM}:${MEMBER}`), EXISTING);

test("every case runs through a synthetic session, reaches only Discord, and leaves the member's overwrite as it was", async (t) => {
  const run = staging(t);
  const revision = REVISION;
  const receipts = await runCases({ ...run, revision });
  assert.equal(receipts.length, CASES.length + 1);
  assert.deepEqual(receipts.at(-1), { case: "final restore", restored: true });
  existing(run);
  assert.equal(run.overwrites.size, 1);
  assert.equal(run.saved(), null, "the journal is cleared once the room is restored");
  if (process.env.B3_REVISION) console.log(JSON.stringify({ revision, receipts }));
  assert.deepEqual(receipts.filter((receipt) => receipt.ok === false), [], `every case answers as ${revision} should`);
  assert.deepEqual(receipts.slice(0, 3).map(({ outcome }) => outcome), ["allowed", "allowed", "allowed"],
    "Play, Resume and Previous reach the player in a live session");
  assert.deepEqual([...run.origins], ["https://discord.com"], "NNTune is answered in-process");
  for (const id of IDS) assert.ok(!JSON.stringify(receipts).includes(id), "receipts carry no IDs");
});

test("a refusal shows the member in the room and the permission reads; absence shows neither", async (t) => {
  const run = staging(t);
  const answers: Record<string, unknown>[] = [];
  await runCases({ ...run, revision: REVISION, probe: async (...args: [string, string, string]) => {
    const answer = await run.probe(...args);
    answers.push(answer);
    return answer;
  } });
  const denied = answers[3] as { status: number; reads: { by: string; read: string; saw?: string }[] };
  const player = denied.reads.filter(({ by }) => by === "player").map(({ read, saw }) => saw ?? read);
  if (REVISION === "candidate") {
    assert.deepEqual([denied.status, player], [403, ["target", "channel", "guild", "member"]],
      "the player read the member in the room, then the room's permissions, and refused");
  } else {
    assert.deepEqual([denied.status, player], [204, ["target"]], "the baseline player checks presence only, then plays");
  }
  const elsewhere = answers[12] as typeof refused;
  assert.deepEqual([elsewhere.status, elsewhere.reads.map(({ read, saw }) => saw ?? read)],
    REVISION === "candidate" ? [403, ["elsewhere"]] : [200, []], "the baseline never asks where the member is before a start");
  const away = answers[13] as typeof refused;
  assert.deepEqual([away.status, away.reads.map(({ read, saw }) => saw ?? read)], [403, ["none"]]);
});

test("a case fails unless the member is where it needs them before and after the call", async (t) => {
  for (const where of [null, OTHER]) {
    const run = staging(t);
    run.voice[MEMBER] = where;
    const receipts = await runCases({ ...run, revision: "candidate" });
    assert.deepEqual(receipts.map(({ case: name, ok, error }) => [name, ok, error]), [
      ["present, permitted: play", false, `presence was ${where ? "elsewhere" : "none"}, the case needs room`],
      ["final restore", undefined, undefined],
    ]);
    existing(run);
  }
  const moved = staging(t);
  const receipts = await runCases({ ...moved, revision: "candidate", probe: async (...args: [string, string, string]) => {
    const answer = await moved.probe(...args);
    moved.voice[MEMBER] = null;
    return answer;
  } });
  assert.deepEqual(receipts[0]!.error, "presence changed to none during the call");
  assert.equal(receipts[0]!.ok, false);
});

test("the fixture must be TWO Staging's voice rooms before anything changes", async (t) => {
  for (const [label, change] of [
    ["another guild", (run: ReturnType<typeof staging>) => ({ ...run.fixture, guild: "100000000000000009" })],
    ["a room twice", (run: ReturnType<typeof staging>) => ({ ...run.fixture, other: ROOM })],
    ["an unknown room", (run: ReturnType<typeof staging>) => ({ ...run.fixture, other: "200000000000000009" })],
  ] as const) {
    const run = staging(t);
    const receipts = await runCases({ ...run, revision: "candidate", fixture: change(run) });
    assert.equal(receipts[0]!.case, "preflight", label);
    assert.deepEqual([run.writes, run.saved()], [[], null], `${label}: nothing written, no journal`);
  }
  const renamed = staging(t, { name: "TogetherWeOwn" });
  assert.equal((await runCases({ ...renamed, revision: "candidate" }))[0]!.case, "preflight");
  assert.deepEqual(renamed.writes, []);
});

test("a failed setup, a failed call or a cut-off run still leaves the member's overwrite as it was", async (t) => {
  const refusedSetup = staging(t);
  let puts = 0;
  const flaky = { ...refusedSetup.discord, put: async (...args: Parameters<typeof refusedSetup.discord.put>) => {
    if (++puts === 1) {
      await refusedSetup.discord.put(...args);
      throw Error("overwrite refused after it applied");
    }
    return refusedSetup.discord.put(...args);
  } };
  const setup = await runCases({ ...refusedSetup, discord: flaky, revision: REVISION });
  assert.deepEqual(setup.at(-2), { case: "present, Use Application Commands denied: play", action: "play", expected: REVISION === "candidate" ? "refused" : "allowed",
    error: "overwrite refused after it applied", restored: true, ok: false });
  existing(refusedSetup);

  const failedCall = staging(t);
  let calls = 0;
  const receipts = await runCases({ ...failedCall, revision: REVISION,
    probe: async (...args: [string, string, string]) => (++calls === 4 ? Promise.reject(Error("probe down")) : failedCall.probe(...args)) });
  assert.deepEqual(receipts.map(({ case: name, restored, error }) => [name, restored, error]).slice(3), [
    ["present, Use Application Commands denied: play", true, "probe down"],
    ["final restore", true, undefined],
  ]);
  existing(failedCall);

  // Cancelled mid-case: the overwrite is still applied and the journal says so. The cleanup step restores it.
  const cut = staging(t);
  await cut.journal.write({ room: ROOM, member: MEMBER, original: { allow: EXISTING.allow, deny: EXISTING.deny } });
  cut.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, allow: EXISTING.allow, deny: String(1n << 10n) });
  assert.equal(await restore(cut), true);
  existing(cut);
  assert.equal(cut.saved(), null);
});

test("cleanup writes nothing when this run changed nothing", async (t) => {
  const untouched = staging(t);
  assert.equal(await restore(untouched), true, "no journal: nothing to restore");
  const settled = staging(t);
  await settled.journal.write({ room: ROOM, member: MEMBER, original: { allow: EXISTING.allow, deny: EXISTING.deny } });
  assert.equal(await restore(settled), true, "the room already matches the snapshot");
  for (const run of [untouched, settled]) {
    assert.deepEqual(run.writes, []);
    existing(run);
  }
  const none = staging(t);
  none.overwrites.clear();
  await none.journal.write({ room: ROOM, member: MEMBER, original: null });
  none.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, allow: "0", deny: String(1n << 20n) });
  assert.equal(await restore(none), true);
  assert.deepEqual([none.writes, none.overwrites.size], [["delete"], 0], "an overwrite only this run added is removed");
});

test("the probe answers only an authorized, unexpired POST and isolates the music Worker's keys", async (t) => {
  const body = { action: "play", channel_id: ROOM, member_id: MEMBER };
  const run = staging(t);
  assert.equal((await run.call(body, { key: "ef".repeat(32) })).status, 401);
  assert.equal((await run.call(body, { method: "GET" })).status, 404);
  assert.equal((await run.call(body, { path: "/interactions" })).status, 404);
  assert.equal((await run.call({ ...body, action: "join" })).status, 400);
  assert.equal((await staging(t, { expires: Date.now() - 1 }).call(body)).status, 404);
  const isolated = probeEnv(run.env as never) as Record<string, unknown>;
  assert.equal(isolated.MUSIC_CONTROL_HMAC, KEY, "a per-run key, never the shared staging one");
  assert.equal(isolated.TWO_BOT, undefined);
  assert.equal(isolated.NNTUNE_API_BASE, "https://b3-offline.nntune.com");
});
