import assert from "node:assert/strict";
import { spawn, type ChildProcess } from "node:child_process";
import { timingSafeEqual } from "node:crypto";
import { once } from "node:events";
import fs, { existsSync } from "node:fs";
import { mkdtemp, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { syncBuiltinESMExports } from "node:module";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { build } from "esbuild";
import { Miniflare, Response as Answer, convertV4MiniflareOptions } from "miniflare";
import probeWorker, { GuildMusic, MusicBot, probeEnv } from "../staging/b3-probe.ts";
import { CAPACITY, CASES, discordClient, fileJournal, lateOutcome, main, MOVE_CASES, outcome, restore, runCapacity, runCases } from "../staging/b3-run.mjs";

const GUILD = "100000000000000001", ROOM = "200000000000000001", OTHER = "200000000000000002", THIRD = "200000000000000003";
const MEMBER = "500000000000000001", ABSENT = "500000000000000002", SECOND = "500000000000000003", THIRD_MEMBER = "500000000000000004";
const KEY = "ab".repeat(32);
// The runner's own Discord identity: its reads are never a music read, so faults skip them.
const RUNNER = "runner-token";
const MUSIC = String((1n << 10n) | (1n << 20n) | (1n << 31n));
// An overwrite the fixture member already holds (Send Messages): every path must leave it exactly as it was.
const EXISTING = { type: 1, allow: String(1n << 11n), deny: "0" };
const IDS = [GUILD, ROOM, OTHER, THIRD, MEMBER, ABSENT, SECOND, THIRD_MEMBER];
// One past Discord's largest ID, which is 2^64 - 1.
const PAST_LAST_ID = String(1n << 64n), LAST_ID = String((1n << 64n) - 1n);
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

/**
 * The probe Worker over a synthetic TWO Staging: one member in ROOM, one in no voice channel, and the run's overwrites.
 * Members can be moved; `pool` players serve the rooms.
 */
function staging(t: TestContext, { expires = Date.now() + 60_000, name = "TWO Staging", pool = 1 } = {}) {
  Object.defineProperty(crypto.subtle, "timingSafeEqual", { configurable: true, value: timingSafeEqual });
  t.after(() => Reflect.deleteProperty(crypto.subtle, "timingSafeEqual"));
  const overwrites = new Map<string, { type: number; allow: string; deny: string }>([[`${ROOM}:${MEMBER}`, EXISTING]]);
  const voice: Record<string, string | null> = { [MEMBER]: ROOM };
  const origins = new Set<string>();
  const writes: string[] = [];
  // A test may answer a read itself, to fail, empty or alter what Discord said: music reads, or with `runner` the runner's own.
  const faults: { read?: (path: string, denied: boolean) => Response | undefined; runner?: (path: string) => Response | undefined } = {};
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
    const moved = new RegExp(`^/guilds/${GUILD}/members/(\\d+)$`).exec(path);
    if (moved && method === "PATCH") {
      writes.push("move");
      const { channel_id } = JSON.parse(String(init.body));
      if (!voice[moved[1]!] || ![ROOM, OTHER, THIRD].includes(channel_id)) return Response.json({ code: 40032 }, { status: 400 });
      voice[moved[1]!] = channel_id;
      return Response.json({ user: { id: moved[1] }, roles: [] });
    }
    const id = path.split("/").at(-1)!;
    const music = new Headers(init.headers).get("authorization") !== `Bot ${RUNNER}`;
    const injected = music ? faults.read?.(path, overwrites.get(`${ROOM}:${MEMBER}`)?.deny !== EXISTING.deny) : faults.runner?.(path);
    if (injected) return injected;
    if (path === `/guilds/${GUILD}/voice-states/${id}`) {
      return voice[id] ? Response.json({ user_id: id, guild_id: GUILD, channel_id: voice[id] }) : Response.json({ code: 10065 }, { status: 404 });
    }
    if (path === `/guilds/${GUILD}`) return Response.json({ id: GUILD, name, owner_id: "1", roles: [{ id: GUILD, permissions: MUSIC }] });
    if (path === `/guilds/${GUILD}/members/${id}`) return Response.json({ user: { id }, roles: [] });
    if (path === `/channels/${id}` && [ROOM, OTHER, THIRD].includes(id)) {
      const list = [...overwrites].filter(([key]) => key.startsWith(`${id}:`)).map(([key, value]) => ({ id: key.split(":")[1], ...value }));
      return Response.json({ id, guild_id: GUILD, type: 2, permission_overwrites: list });
    }
    return new Response(null, { status: 404 });
  });
  // The runner's Discord calls skip the probe's recording, as they do from the workflow's machine.
  const unrecorded = globalThis.fetch;
  const bots = new Map<string, MusicBot>();
  const env: Record<string, unknown> = {
    MUSIC_SMOKE_AUTH: KEY, MUSIC_SMOKE_EXPIRES_AT: String(expires), MUSIC_GUILD_ID: GUILD, MUSIC_POOL_SIZE: String(pool),
    MUSIC_BOT_TOKEN_1: "player-one", ...(pool > 1 ? { MUSIC_BOT_TOKEN_2: "player-two" } : {}),
    MUSIC_CONTROL_HMAC: "cd".repeat(32), TWO_BOT: { fetch: () => assert.fail("two-bot is never called") },
    GUILD_MUSIC: { idFromName: (id: string) => ({ name: id }), getByName: () => music },
    MUSIC_BOT: { getByName: (id: string) => {
      assert.ok(Array.from({ length: pool }, (_, at) => `${GUILD}:${at + 1}`).includes(id), "only the pool's players are asked");
      if (!bots.has(id)) bots.set(id, new MusicBot(objectState(t, id) as never, env as never));
      return bots.get(id);
    } },
  };
  const music = new GuildMusic(objectState(t, GUILD) as never, env as never);
  const call = (body: unknown, { key = KEY, method = "POST", path = "/b3-probe", headers = {} } = {}) =>
    probeWorker.fetch(new Request(`https://two-music-staging.example${path}`, { method, headers: { authorization: `Bearer ${key}`, ...headers },
      ...(method === "POST" ? { body: JSON.stringify(body) } : {}) }), env as never);
  const discord = discordClient(RUNNER, GUILD, unrecorded);
  let saved: unknown = null;
  const journal = { read: async () => saved, write: async (state: unknown) => { saved = state; }, clear: async () => { saved = null; } };
  const probe = async (action: string, channel_id: string, member_id: string, nonce: string, hold?: boolean) => {
    const response = await call({ action, channel_id, member_id, nonce, ...(hold ? { hold } : {}) });
    assert.equal(response.status, 200);
    return response.json();
  };
  const control = async (action: string, nonce: string) => {
    const response = await call({ action, nonce });
    assert.equal(response.status, 200);
    return response.json();
  };
  const sessions = async (channels: string[], nonce: string) => {
    const response = await call({ action: "rooms", channels, nonce });
    assert.equal(response.status, 200);
    return response.json();
  };
  const fixture = { guild: GUILD, room: ROOM, other: OTHER, member: MEMBER, absent: ABSENT };
  return { env, call, probe, control, sessions, discord, unrecorded, journal, overwrites, voice, origins, writes, fixture, faults, saved: () => saved };
}

// The player a cut-off run started, released after its room's settings are restored.
const RELEASED = { case: "final stop: room 1", restored: true };
const named = (receipts: Record<string, unknown>[], name: string) => receipts.find(({ case: at }) => at === name);
const existing = (run: ReturnType<typeof staging>) => assert.deepEqual(run.overwrites.get(`${ROOM}:${MEMBER}`), EXISTING);
const restoredBy = async (...args: Parameters<typeof restore>) => (await restore(...args)).restored;

test("every case runs through a synthetic session, reaches only Discord, and leaves the member's overwrite as it was", async (t) => {
  const run = staging(t);
  const revision = REVISION;
  const receipts = await runCases({ ...run, revision });
  assert.equal(receipts.length, CASES.length + 1);
  assert.deepEqual(receipts.at(-1), { case: "final restore", restored: true });
  existing(run);
  assert.equal(run.overwrites.size, 1);
  assert.equal(run.saved(), null, "the journal is cleared once the room is restored");
  if (process.env.B3_REVISION) console.log(JSON.stringify({ revision, discord: "synthetic", player: "synthetic", receipts }));
  assert.deepEqual(receipts.filter((receipt) => receipt.ok === false), [], `every case answers as ${revision} should`);
  assert.deepEqual(receipts.slice(0, 3).map(({ outcome }) => outcome), ["allowed", "allowed", "allowed"],
    "Play, Resume and Previous reach the player in a live session");
  assert.deepEqual([...run.origins], ["https://discord.com"], "NNTune is answered in-process");
  for (const id of IDS) assert.ok(!JSON.stringify(receipts).includes(id), "receipts carry no IDs");
});

test("the probe checks Connect again before leasing a free player for a member start", async (t) => {
  const run = staging(t);
  let channels = 0;
  run.faults.read = (path) => {
    if (path === `/channels/${ROOM}` && ++channels === 2) {
      run.overwrites.set(`${ROOM}:${MEMBER}`, { ...EXISTING, deny: String(1n << 20n) });
    }
    return undefined;
  };
  const answer = await run.probe("play", ROOM, MEMBER, "ab".repeat(16)) as { status: number; reads: { by: string; read: string }[] };
  if (SERVED === "baseline") {
    assert.equal(answer.status, 204, "the baseline checks only voice presence");
    return;
  }
  assert.equal(answer.status, 403);
  assert.deepEqual(answer.reads.filter(({ read }) => read === "channel").map(({ by }) => by), ["guild", "guild"]);
  assert.deepEqual((await run.sessions([ROOM, OTHER], "ac".repeat(16))).rooms, [null, null]);
});

test("a refusal shows the member in the room and the permission reads; absence shows neither", async (t) => {
  const run = staging(t);
  const answers: Record<string, unknown>[] = [];
  await runCases({ ...run, revision: REVISION, probe: async (...args: [string, string, string, string]) => {
    const answer = await run.probe(...args);
    answers.push(answer);
    return answer;
  } });
  const denied = answers[3] as { status: number; reads: { by: string; read: string; as: string; saw?: string }[] };
  assert.ok(answers.every((answer) => (answer as typeof denied).reads.every(({ as }) => as === "player")),
    "every Discord read the music code made used the player identity's token");
  const player = denied.reads.filter(({ by }) => by === "player").map(({ read, saw }) => saw ?? read);
  if (REVISION === "candidate") {
    assert.deepEqual([denied.status, player], [403, ["target", "channel", "guild", "member"]],
      "the player read the member in the room, then the room's permissions, and refused");
  } else {
    assert.deepEqual([denied.status, player], [204, ["target"]], "the baseline player checks presence only, then plays");
  }
  const elsewhere = answers[13] as typeof refused;
  assert.deepEqual([elsewhere.status, elsewhere.reads.map(({ read, saw }) => saw ?? read)],
    REVISION === "candidate" ? [403, ["elsewhere"]] : [200, []], "the baseline never asks where the member is before a start");
  const away = answers[14] as typeof refused;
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
  const receipts = await runCases({ ...moved, revision: "candidate", probe: async (...args: [string, string, string, string]) => {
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
    ["the other room's answer naming the first", (run: ReturnType<typeof staging>) => {
      run.faults.runner = (path) => path === `/channels/${OTHER}` ? Response.json({ id: ROOM, guild_id: GUILD, type: 2, permission_overwrites: [] }) : undefined;
      return run.fixture;
    }],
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
  assert.deepEqual(setup.at(-1), RELEASED);
  assert.deepEqual(named(setup, "present, Use Application Commands denied: play"), { case: "present, Use Application Commands denied: play", action: "play", expected: REVISION === "candidate" ? "refused" : "allowed",
    error: "the call failed", restored: true, ok: false });
  existing(refusedSetup);

  const failedCall = staging(t);
  let calls = 0;
  const receipts = await runCases({ ...failedCall, revision: REVISION,
    probe: async (...args: [string, string, string, string]) => (++calls === 4 ? Promise.reject(Error("probe down")) : failedCall.probe(...args)) });
  assert.deepEqual(receipts.map(({ case: name, restored, error }) => [name, restored, error]).slice(3), [
    ["present, Use Application Commands denied: play", true, "the call failed"],
    ["final restore", true, undefined],
    ["final stop: room 1", true, undefined],
  ]);
  existing(failedCall);

  // Cancelled mid-case: the overwrite is still applied and the journal says so. The cleanup step restores it.
  const cut = staging(t);
  await cut.journal.write({ room: ROOM, member: MEMBER, original: { allow: EXISTING.allow, deny: EXISTING.deny }, applied: { allow: EXISTING.allow, deny: String(1n << 10n) } });
  cut.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, allow: EXISTING.allow, deny: String(1n << 10n) });
  assert.equal(await restoredBy(cut), true);
  existing(cut);
  assert.equal(cut.saved(), null);
});

test("a change to the listener's overwrite made outside the run stays, and the run says so instead of undoing it", async (t) => {
  // Someone else's change during or between cases: deny Manage Messages, which no case uses.
  const edit = { type: 1, allow: EXISTING.allow, deny: String(1n << 13n) };
  const kept = "the listener's overwrite was changed outside the run, so it was left as it is";
  const during = (call: number) => (run: ReturnType<typeof staging>) => {
    let calls = 0;
    return { probe: async (...args: [string, string, string, string]) => {
      if (++calls === call) run.overwrites.set(`${ROOM}:${MEMBER}`, edit);
      return run.probe(...args);
    } };
  };
  const between = (run: ReturnType<typeof staging>) => {
    let reads = 0;
    // The seventh read of the room is the permitted Previous call's last; the edit lands before the first denial.
    return { discord: { ...run.discord, channel: async (id: string) => {
      const answer = await run.discord.channel(id);
      if (id === ROOM && ++reads === 7) run.overwrites.set(`${ROOM}:${MEMBER}`, edit);
      return answer;
    } } };
  };
  // Once the first denial is undone and journaled as such, someone sets the very overwrite that denial had written.
  const same = (run: ReturnType<typeof staging>) => {
    let settled = 0;
    return { journal: { ...run.journal, write: async (state: { applied: unknown }) => {
      await run.journal.write(state);
      if (state.applied === null && ++settled === 2) run.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, allow: EXISTING.allow, deny: String(1n << 31n) });
    } } };
  };
  for (const [label, change, writes, edited] of [["during a permitted play, before any write of the run's", during(1), [], edit],
    ["during a denial, after the run's write", during(4), ["put"], edit], ["between cases, before the run's first write", between, [], edit],
    ["to the value of a denial the run already undid", same, ["put", "put"], { type: 1, allow: EXISTING.allow, deny: String(1n << 31n) }]] as const) {
    const run = staging(t);
    const receipts = await runCases({ ...run, revision: REVISION, ...change(run) });
    assert.deepEqual(run.overwrites.get(`${ROOM}:${MEMBER}`), edited, `${label}: the edit stays`);
    assert.deepEqual(run.writes, writes, `${label}: the run wrote only its own denial`);
    assert.ok(receipts.some((receipt) => receipt.ok === false && receipt.case !== "final restore"), `${label}: a case fails`);
    assert.deepEqual(receipts.slice(-2), [{ case: "final restore", restored: false, error: kept }, RELEASED], label);
    assert.notEqual(run.saved(), null, `${label}: the journal stays for an operator`);
    assert.deepEqual(await restore(run), { restored: false, error: kept }, `${label}: a repeat restore still writes nothing`);
    assert.deepEqual(run.writes, writes, `${label}: still only the run's own write`);
  }
});

test("cleanup writes nothing when this run changed nothing", async (t) => {
  const untouched = staging(t);
  assert.equal(await restoredBy(untouched), true, "no journal: nothing to restore");
  const settled = staging(t);
  await settled.journal.write({ room: ROOM, member: MEMBER, original: { allow: EXISTING.allow, deny: EXISTING.deny }, applied: null });
  assert.equal(await restoredBy(settled), true, "the room already matches the snapshot");
  for (const run of [untouched, settled]) {
    assert.deepEqual(run.writes, []);
    existing(run);
  }
  const none = staging(t);
  none.overwrites.clear();
  await none.journal.write({ room: ROOM, member: MEMBER, original: null, applied: { allow: "0", deny: String(1n << 20n) } });
  none.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, allow: "0", deny: String(1n << 20n) });
  assert.equal(await restoredBy(none), true);
  assert.deepEqual([none.writes, none.overwrites.size], [["delete"], 0], "an overwrite only this run added is removed");
});

const APP = 1n << 31n;
/** A candidate refusal as the probe reports it when every read succeeded: the shape each fault below breaks. */
const refusal = () => ({ action: "play", status: 403, kind: null, received: [] as string[], reads: [
  { by: "player", read: "voice", as: "player", status: 200, about: "caller", saw: "target" },
  { by: "player", read: "channel", as: "player", status: 200, about: "room" },
  { by: "player", read: "guild", as: "player", status: 200, about: "fixture" },
  { by: "player", read: "member", as: "player", status: 200, about: "caller" },
], permissions: { missing: ["use_application_commands"], overwrite: { allow: "2048", deny: String(APP) } } as
  { missing: string[]; overwrite: { allow: string; deny: string } | null } | null });

test("a refusal counts only with every read successful, by the player identity, about this call, showing the intended denial", () => {
  assert.equal(outcome(refusal(), APP), "refused");
  const broken: [string, (answer: ReturnType<typeof refusal>) => void][] = [
    ["member lookup 404 (musicRefusal answers 403 for missing data too)", (a) => { a.reads[3]!.status = 404; a.permissions = null; }],
    ["channel read failed", (a) => { a.reads[1]!.status = 503; a.permissions = null; }],
    ["guild read missing", (a) => { a.reads.splice(2, 1); }],
    ["a read by another identity", (a) => { a.reads[2]!.as = "other"; }],
    ["the voice read by another identity", (a) => { a.reads[0]!.as = "other"; }],
    ["the voice read failed", (a) => { a.reads[0]!.status = 500; a.reads[0]!.saw = "unknown"; }],
    ["another member's lookup", (a) => { a.reads[3]!.about = "other"; }],
    ["another room's read", (a) => { a.reads[1]!.about = "other"; }],
    ["no permissions recomputed", (a) => { a.permissions = null; }],
    ["a different bit missing", (a) => { a.permissions!.missing = ["connect"]; }],
    ["an extra bit missing", (a) => { a.permissions!.missing = ["connect", "use_application_commands"]; }],
    ["the overwrite not in effect", (a) => { a.permissions!.overwrite = null; }],
    ["no overwrite in the evidence", (a) => { delete (a.permissions as { overwrite?: unknown }).overwrite; }],
    ["the overwrite denies another bit", (a) => { a.permissions!.overwrite = { allow: "0", deny: String(1n << 20n) }; }],
    ["the player received the command", (a) => { a.received = ["enqueue"]; }],
    ["no voice read at all", (a) => { a.reads.shift(); }],
    ["each missing bit in its own list", (a) => { a.permissions!.missing = [["use_application_commands"]] as never; }],
    ["the missing bits nested in a list", (a) => { a.permissions!.missing = [["use_application_commands", "connect"]] as never; }],
    ["the voice read failed yet places the caller in the room", (a) => { a.reads[0]!.status = 503; }],
    ["a read status that is not an HTTP status", (a) => { a.reads[1]!.status = Number(ROOM); }],
    ["missing bits as a string", (a) => { (a.permissions as { missing: unknown }).missing = "use_application_commands"; }],
    ["a missing bit named twice", (a) => { a.permissions!.missing = ["use_application_commands", "use_application_commands"]; }],
    ["an overwrite deny that is not a bit string", (a) => { a.permissions!.overwrite = { allow: "0", deny: `${APP}x` }; }],
  ];
  for (const [label, damage] of broken) {
    const answer = refusal();
    damage(answer);
    assert.equal(outcome(answer, APP), "unproven", label);
  }
  assert.equal(outcome(refusal(), 1n << 20n), "unproven", "a refusal for a bit the case did not deny");
  // Every denial case the run makes: its own missing bit counts, the same bit in a nested list never does.
  for (const [name, bit] of [["view_channel", 1n << 10n], ["connect", 1n << 20n], ["use_application_commands", APP]] as const) {
    for (const action of ["play", "resume", "previous"]) {
      const denial = { ...refusal(), action, permissions: { missing: [name] as unknown[], overwrite: { allow: "2048", deny: String(bit) } } };
      assert.equal(outcome(denial as never, bit), "refused", `${action}, ${name} denied`);
      denial.permissions.missing = [[name]];
      assert.equal(outcome(denial as never, bit), "unproven", `${action}, ${name} denied, nested`);
    }
  }
});

test("a start counts on the candidate only with every permission read and no missing bit; the baseline reads none", () => {
  const started = (action: string) => ({ action, status: 204, kind: null, received: [action === "play" ? "enqueue" : action], permissions: null as
    { missing: string[]; overwrite: null } | null, reads: [{ by: "player", read: "voice", as: "player", status: 200, about: "caller", saw: "target" }] });
  const checked = (action: string, missing: string[] = []) => ({ ...started(action), permissions: { missing, overwrite: null }, reads: [
    ...started(action).reads, ...([["channel", "room"], ["guild", "fixture"], ["member", "caller"]] as const)
      .map(([read, about]) => ({ by: "player", read, as: "player", status: 200, about }))] });
  for (const action of ["play", "resume", "previous"]) {
    assert.equal(outcome(started(action), 0n, "baseline"), "allowed", `baseline ${action} starts without permission reads`);
    assert.equal(outcome(started(action), 0n, "candidate"), "unproven", `candidate ${action} without permission reads`);
    assert.equal(outcome(checked(action), 0n, "candidate"), "allowed", `candidate ${action} with whole evidence`);
    assert.equal(outcome({ ...checked(action), permissions: null }, 0n, "candidate"), "unproven", `candidate ${action}, no permissions`);
    assert.equal(outcome({ ...checked(action), permissions: { missing: [] } } as never, 0n, "candidate"), "unproven", `candidate ${action}, no overwrite field`);
    assert.equal(outcome(checked(action, ["connect"]), 0n, "candidate"), "unproven", `candidate ${action}, a bit missing`);
    const partial = checked(action);
    partial.reads.splice(2, 1);
    assert.equal(outcome(partial, 0n, "candidate"), "unproven", `candidate ${action}, no guild read`);
    // P10 permits one start: the command delivered twice, or with anything else, is not the start the case asked for.
    for (const [revision, answer] of [["baseline", started(action)], ["candidate", checked(action)]] as const) {
      assert.equal(outcome({ ...answer, received: [...answer.received, ...answer.received] }, 0n, revision), "unproven", `${revision} ${action} delivered twice`);
      assert.equal(outcome({ ...answer, received: [...answer.received, "skip"] }, 0n, revision), "unproven", `${revision} ${action} and another command`);
      assert.equal(outcome({ ...answer, reads: [{ ...answer.reads[0]!, status: 503 }, ...answer.reads.slice(1)] }, 0n, revision), "unproven",
        `${revision} ${action} with a failed voice read that places the caller`);
    }
    assert.equal(outcome({ ...checked(action), permissions: { missing: "", overwrite: null } } as never, 0n, "candidate"), "unproven",
      `candidate ${action}, missing bits that are not a list`);
    assert.equal(outcome({ ...started(action), permissions: { missing: [], overwrite: null } }, 0n, "baseline"), "unproven",
      `baseline ${action}, permissions no read supports`);
  }
  assert.equal(outcome(started("stop"), 0n, "candidate"), "allowed", "stop reads no permission on either revision");
});

test("a run whose starts lose their permission reads fails on the candidate and still passes on the baseline, which reads none", async (t) => {
  const run = staging(t);
  type Answer = { status: number; reads: { read: string }[]; permissions: unknown };
  const receipts = await runCases({ ...run, revision: REVISION, probe: async (...args: [string, string, string, string]) => {
    const answer = await run.probe(...args) as Answer;
    return answer.status === 204 ? { ...answer, reads: answer.reads.filter(({ read }) => read === "voice"), permissions: null } : answer;
  } });
  const first = receipts.find((receipt) => receipt.ok === false);
  assert.deepEqual([first?.case, first?.outcome], REVISION === "candidate" ? ["present, permitted: play", "unproven"] : [undefined, undefined]);
  existing(run);
});

test("absence needs Discord to place the member elsewhere or in no voice channel; an unknown voice state proves nothing", () => {
  const away = (saw: string, status = 200) => ({ action: "resume", status: 403, kind: null, received: [], permissions: null,
    reads: [{ by: "player", read: "voice", as: "player", status, about: "caller", saw }] });
  assert.equal(outcome(away("elsewhere")), "absent");
  assert.equal(outcome(away("none", 404)), "absent");
  assert.equal(outcome(away("unknown", 404)), "unproven", "a 404 that is not Unknown Voice State");
  assert.equal(outcome(away("unknown", 500)), "unproven");
  assert.equal(outcome({ ...away("none", 404), received: ["resume"] }), "unproven");
});

test("on the candidate, Discord answers that fail, mismatch or come from elsewhere fail the run", { skip: SERVED !== "candidate" && "needs #3423's source" }, async (t) => {
  const faults: [string, (path: string, denied: boolean) => Response | undefined][] = [
    ["member lookup 404 while a denial is set", (path, denied) => denied && path.startsWith(`/guilds/${GUILD}/members/`) ? new Response(null, { status: 404 }) : undefined],
    ["channel read 500 while a denial is set", (path, denied) => denied && path === `/channels/${ROOM}` ? new Response(null, { status: 500 }) : undefined],
    ["guild read fails while a denial is set", (path, denied) => denied && path === `/guilds/${GUILD}` ? new Response("{", { status: 200 }) : undefined],
    ["the room answers with another guild's overwrites", (path, denied) => denied && path === `/channels/${ROOM}`
      ? Response.json({ guild_id: "100000000000000009", permission_overwrites: [{ id: MEMBER, type: 1, allow: "0", deny: String(1n << 10n) }] }) : undefined],
    ["the room shows a different denial than the case set", (path, denied) => denied && path === `/channels/${ROOM}`
      ? Response.json({ guild_id: GUILD, permission_overwrites: [{ id: MEMBER, type: 1, allow: "0", deny: String(1n << 20n) }] }) : undefined],
    ["the player's voice read fails", (path, denied) => denied && path.includes("/voice-states/") ? new Response(null, { status: 503 }) : undefined],
  ];
  for (const [label, fault] of faults) {
    const run = staging(t);
    run.faults.read = fault;
    const receipts = await runCases({ ...run, revision: "candidate" });
    const first = receipts.find((receipt) => receipt.ok === false);
    assert.equal(first?.case, "present, Use Application Commands denied: play", label);
    assert.notEqual(first?.outcome, "refused", label);
    existing(run);
  }
});

test("on the candidate, an answer about another member, room or guild than the one asked for proves no refusal", { skip: SERVED !== "candidate" && "needs #3423's source" }, async (t) => {
  const others: [string, (path: string, run: ReturnType<typeof staging>) => Response | undefined][] = [
    ["the member lookup answers for another user", (path) => path === `/guilds/${GUILD}/members/${MEMBER}` ? Response.json({ user: { id: ABSENT }, roles: [] }) : undefined],
    ["the member lookup names no user", (path) => path === `/guilds/${GUILD}/members/${MEMBER}` ? Response.json({ roles: [] }) : undefined],
    ["the room read answers for another room", (path, run) => path === `/channels/${ROOM}` ? Response.json({ id: OTHER, guild_id: GUILD, type: 2,
      permission_overwrites: [{ id: MEMBER, ...run.overwrites.get(`${ROOM}:${MEMBER}`) }] }) : undefined],
    ["the room read places the room in another guild", (path, run) => path === `/channels/${ROOM}` ? Response.json({ id: ROOM,
      guild_id: "100000000000000009", type: 2, permission_overwrites: [{ id: MEMBER, ...run.overwrites.get(`${ROOM}:${MEMBER}`) }] }) : undefined],
    ["the guild read answers for another guild", (path) => path === `/guilds/${GUILD}` ? Response.json({ id: "100000000000000009", owner_id: "1",
      roles: [{ id: GUILD, permissions: MUSIC }] }) : undefined],
  ];
  for (const [label, other] of others) {
    const run = staging(t);
    run.faults.read = (path) => other(path, run);
    const receipts = await runCases({ ...run, revision: "candidate" });
    const first = receipts.find((receipt) => receipt.ok === false);
    // The candidate reads permissions before a permitted start too, so the first call already proves nothing.
    assert.deepEqual([first?.case, first?.outcome], ["present, permitted: play", "unproven"], label);
    assert.equal(receipts.filter((receipt) => receipt.outcome === "refused").length, 0, `${label}: no refusal counts`);
    existing(run);
  }
});

test("on either revision, an answer not for the exact call, or evidence of another action, fails the case", async (t) => {
  type Answer = { request: Record<string, string>; received: string[] };
  const altered: [string, (answer: Answer) => Answer, string][] = [
    ["another action", (a) => ({ ...a, request: { ...a.request, action: "resume" } }), "the probe's answer is not for this call"],
    ["another room", (a) => ({ ...a, request: { ...a.request, channel_id: OTHER } }), "the probe's answer is not for this call"],
    ["another member", (a) => ({ ...a, request: { ...a.request, member_id: ABSENT } }), "the probe's answer is not for this call"],
    ["another guild", (a) => ({ ...a, request: { ...a.request, guild_id: "100000000000000009" } }), "the probe's answer is not for this call"],
    ["another call's nonce", (a) => ({ ...a, request: { ...a.request, nonce: "0f".repeat(16) } }), "the probe's answer is not for this call"],
    ["no request", ({ request: _, ...a }) => a as Answer, "the probe's answer is not for this call"],
    ["an extra request field", (a) => ({ ...a, request: { ...a.request, extra: "1" } }), "the probe's answer is not for this call"],
    ["resume received for play", (a) => ({ ...a, action: "resume", received: ["resume"] } as Answer), ""],
    ["enqueue received twice", (a) => ({ ...a, received: [...a.received, ...a.received] }), ""],
    ["a status that is a fixture ID", (a) => ({ ...a, status: Number(ROOM) } as Answer), "the probe's answer is malformed"],
    ["an overwrite that is not bit strings", (a) => ({ ...a, permissions: { missing: [], overwrite: { allow: "0", deny: `${ROOM}x` } } } as Answer),
      "the probe's answer is malformed"],
    ["received that is not a list", (a) => ({ ...a, received: ROOM } as unknown as Answer), "the probe's answer is malformed"],
    ["a read whose status is a fixture ID", (a) => ({ ...a, reads: [{ read: "voice", as: "player", status: Number(MEMBER), about: "caller", saw: "unknown" }] } as Answer),
      "the probe's answer is malformed"],
  ];
  for (const [label, change, error] of altered) {
    const run = staging(t);
    const receipts = await runCases({ ...run, revision: REVISION, probe: async (...args: [string, string, string, string]) =>
      change(await run.probe(...args) as Answer) });
    const first = receipts.find((receipt) => receipt.ok === false);
    assert.equal(first?.case, "present, permitted: play", label);
    assert.deepEqual([first?.error ?? "", first?.outcome ?? "unproven"], [error, "unproven"], label);
    if (error) assert.ok(!("status" in first!), `${label}: the receipt copies no status`);
    existing(run);
  }
});

test("on the candidate, permission answers that are not whole and consistent prove no refusal", { skip: SERVED !== "candidate" && "needs #3423's source" }, async (t) => {
  const member = (roles: unknown) => (path: string) => path === `/guilds/${GUILD}/members/${MEMBER}` ? Response.json({ user: { id: MEMBER }, roles }) : undefined;
  const server = (body: Record<string, unknown>) => (path: string) => path === `/guilds/${GUILD}` ? Response.json({ id: GUILD, owner_id: "1", roles: [{ id: GUILD, permissions: MUSIC }], ...body }) : undefined;
  const room = (list: unknown[]) => (path: string) => path === `/channels/${ROOM}` ? Response.json({ id: ROOM, guild_id: GUILD, type: 2, permission_overwrites: list }) : undefined;
  const faults: [string, (path: string, denied: boolean) => Response | undefined][] = [
    ["a null in the member's roles while denied", (path, denied) => denied ? member([null])(path) : undefined],
    ["a null in the member's roles", member([null])],
    ["@everyone listed as a held role", member([GUILD])],
    ["a role the guild does not list", member(["300000000000000001"])],
    ["a held role twice", (path) => server({ roles: [{ id: GUILD, permissions: MUSIC }, { id: "300000000000000001", permissions: "0" }] })(path)
      ?? member(["300000000000000001", "300000000000000001"])(path)],
    ["roles that are not a list", member({})],
    // Each answer below would otherwise yield the very permissions the case expects, so only the shape check refuses it.
    ["a guild without @everyone", (path) => server({ roles: [{ id: "300000000000000001", permissions: MUSIC }] })(path)
      ?? member(["300000000000000001"])(path)],
    ["a guild role without permissions", server({ roles: [{ id: GUILD, permissions: MUSIC }, { id: "300000000000000001" }] })],
    ["a guild role listed twice", server({ roles: [{ id: GUILD, permissions: "0" }, { id: GUILD, permissions: MUSIC }] })],
    ["a guild without an owner", server({ owner_id: null })],
    ["an overwrite with a numeric deny", room([{ id: MEMBER, type: 1, allow: "0", deny: 1024 }])],
    ["an overwrite type that is a string", room([{ id: MEMBER, type: "1", allow: "0", deny: "0" }])],
    ["the member's overwrite twice", room([{ id: MEMBER, ...EXISTING }, { id: MEMBER, ...EXISTING }])],
  ];
  for (const [label, fault] of faults) {
    const run = staging(t);
    run.faults.read = fault;
    const receipts = await runCases({ ...run, revision: "candidate" });
    assert.equal(receipts.filter((receipt) => receipt.outcome === "refused").length, 0, `${label}: no refusal counts`);
    assert.ok(receipts.some((receipt) => receipt.outcome === "unproven"), `${label}: the case fails`);
    existing(run);
  }
});

test("on either revision, a denial that is not in effect for the member before and after the call fails the case", async (t) => {
  const ignored = staging(t);
  const discord = { ...ignored.discord, put: async () => {} };
  const receipts = await runCases({ ...ignored, discord, revision: REVISION });
  assert.deepEqual(receipts.map(({ case: name, ok, error }) => [name, ok, error]).slice(3), [
    ["present, Use Application Commands denied: play", false, "the case's overwrite was not in effect before the call"],
    ["final restore", undefined, undefined],
    ["final stop: room 1", undefined, undefined],
  ], "a denial write Discord ignored stops the run instead of passing as allowed");
  const elsewhere = staging(t);
  const misdirected = { ...elsewhere.discord, put: (room: string, _member: string, bits: { allow: string; deny: string }) => elsewhere.discord.put(room, ABSENT, bits) };
  const wrong = await runCases({ ...elsewhere, discord: misdirected, revision: REVISION });
  assert.equal(wrong[3]?.error, "the case's overwrite was not in effect before the call", "a denial written for another member");
  const reverted = staging(t);
  let calls = 0;
  const lapsed = await runCases({ ...reverted, revision: REVISION, probe: async (...args: [string, string, string, string]) => {
    const answer = await reverted.probe(...args);
    if (++calls === 4) reverted.overwrites.set(`${ROOM}:${MEMBER}`, EXISTING);
    return answer;
  } });
  assert.deepEqual([lapsed[3]?.ok, lapsed[3]?.error], [false, "the case's overwrite was not in effect after the call"], "a denial gone by the end of the call");
  for (const run of [ignored, elsewhere, reverted]) existing(run);
});

test("a stop's answer waits for the player's release, so the next call finds the session over however late the release is", async (t) => {
  const onStop = MusicBot.prototype.onStop;
  t.mock.method(MusicBot.prototype, "onStop", async function (this: MusicBot, ...args: Parameters<typeof onStop>) {
    await new Promise((resolve) => setTimeout(resolve, 200));
    return onStop.apply(this, args);
  });
  const run = staging(t);
  const receipts = await runCases({ ...run, revision: REVISION });
  assert.deepEqual(receipts.slice(-3).map(({ case: name, outcome, ok }) => [name, outcome, ok]),
    [["present, permitted: stop", "allowed", true], ["after stop: resume", "none", true], ["final restore", undefined, undefined]]);
  existing(run);
});

test("a voice 404 that is not Unknown Voice State leaves the member's whereabouts unknown, not absent", async (t) => {
  const run = staging(t);
  run.faults.read = (path) => path === `/guilds/${GUILD}/voice-states/${ABSENT}` ? new Response(null, { status: 404 }) : undefined;
  const receipts = await runCases({ ...run, revision: REVISION });
  const first = receipts.find((receipt) => receipt.ok === false);
  assert.deepEqual([first?.case, first?.outcome], ["in no voice channel: play", "unproven"]);
  existing(run);
});

test("a voice answer without this member, this guild and a room ID is unknown to the player and to the runner, never absent", async (t) => {
  const partial: [string, unknown][] = [
    ["no channel_id", { user_id: "ID", guild_id: GUILD }], ["a null channel_id", { user_id: "ID", guild_id: GUILD, channel_id: null }],
    ["an empty channel_id", { user_id: "ID", guild_id: GUILD, channel_id: "" }],
    ["a channel_id that is no ID", { user_id: "ID", guild_id: GUILD, channel_id: "lobby" }],
    ["another user", { user_id: "500000000000000009", guild_id: GUILD, channel_id: OTHER }], ["no user_id", { guild_id: GUILD, channel_id: OTHER }],
    ["another guild", { user_id: "ID", guild_id: "100000000000000009", channel_id: OTHER }], ["no guild_id", { user_id: "ID", channel_id: OTHER }],
    ["a channel_id past Discord's largest ID", { user_id: "ID", guild_id: GUILD, channel_id: PAST_LAST_ID }],
  ];
  const answer = (body: unknown, id: string) => Response.json(JSON.parse(JSON.stringify(body).replace('"ID"', `"${id}"`)));
  for (const [label, body] of partial) {
    // The player reads the member in no voice channel: Discord's answer must say where, or nothing is proven.
    const player = staging(t);
    player.faults.read = (path) => path === `/guilds/${GUILD}/voice-states/${ABSENT}` ? answer(body, ABSENT) : undefined;
    const receipts = await runCases({ ...player, revision: REVISION });
    const first = receipts.find((receipt) => receipt.ok === false);
    assert.deepEqual([first?.case, first?.outcome], ["in no voice channel: play", "unproven"], `player, ${label}`);
    existing(player);
    // The runner reads where the member is before each call: the same answer leaves it unknown and stops the run.
    for (const id of [MEMBER, ABSENT]) {
      const runner = staging(t);
      runner.faults.runner = (path) => path === `/guilds/${GUILD}/voice-states/${id}` ? answer(body, id) : undefined;
      const stopped = (await runCases({ ...runner, revision: REVISION })).find((receipt) => receipt.ok === false);
      assert.equal(stopped?.error, `presence was unknown, the case needs ${id === MEMBER ? "room" : "none"}`, `runner, ${label}`);
      existing(runner);
    }
  }
  // Discord's largest ID is still a room: the player places the member elsewhere, which proves absence.
  const largest = staging(t);
  largest.faults.read = (path) => path === `/guilds/${GUILD}/voice-states/${ABSENT}` ? answer({ user_id: "ID", guild_id: GUILD, channel_id: LAST_ID }, ABSENT) : undefined;
  assert.deepEqual((await runCases({ ...largest, revision: REVISION })).filter((receipt) => receipt.ok === false), []);
});

test("restore writes nothing for a malformed or wrong-target snapshot, or a room without whole permission data", async (t) => {
  const good = { room: ROOM, member: MEMBER, original: { allow: EXISTING.allow, deny: EXISTING.deny }, applied: { allow: EXISTING.allow, deny: String(1n << 10n) } };
  const snapshots: [string, unknown][] = [
    ["original false", { ...good, original: false }], ["original a string", { ...good, original: "0" }],
    ["original without deny", { ...good, original: { allow: "0" } }], ["original with a number", { ...good, original: { allow: 0, deny: "0" } }],
    ["original with an extra field", { ...good, original: { ...good.original, type: 0 } }], ["a room that is no ID", { ...good, room: "room" }],
    ["no member", { room: ROOM, original: null }], ["another room", { ...good, room: OTHER }],
    ["another member", { ...good, member: ABSENT }],
    ["no record of the run's own change", { room: ROOM, member: MEMBER, original: good.original }],
    ["the run's own change malformed", { ...good, applied: { deny: "1024" } }],
  ];
  for (const [label, saved] of snapshots) {
    const run = staging(t);
    run.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, allow: EXISTING.allow, deny: String(1n << 10n) });
    run.overwrites.set(`${OTHER}:${MEMBER}`, EXISTING);
    await run.journal.write(saved);
    assert.deepEqual(await restore(run), { restored: false, error: "the journal is not a snapshot of the fixture room's listener" }, label);
    assert.deepEqual(run.writes, [], `${label}: nothing written`);
    assert.notEqual(run.saved(), null, `${label}: the journal stays for an operator`);
  }
  const rooms: [string, (path: string) => Response | undefined][] = [
    ["no overwrite list", () => Response.json({ id: ROOM, guild_id: GUILD, type: 2 })],
    ["another guild's room", () => Response.json({ id: ROOM, guild_id: "100000000000000009", type: 2, permission_overwrites: [] })],
    ["a text channel", () => Response.json({ id: ROOM, guild_id: GUILD, type: 0, permission_overwrites: [] })],
    ["an overwrite without allow", () => Response.json({ id: ROOM, guild_id: GUILD, type: 2, permission_overwrites: [{ id: MEMBER, type: 1, deny: "0" }] })],
    ["the member twice", () => Response.json({ id: ROOM, guild_id: GUILD, type: 2,
      permission_overwrites: [{ id: MEMBER, ...EXISTING }, { id: MEMBER, ...EXISTING, deny: "1024" }] })],
    // Read as "no overwrite", either would let a restore delete or replace the listener's real one.
    ["the member's overwrite with an empty ID", () => Response.json({ id: ROOM, guild_id: GUILD, type: 2, permission_overwrites: [{ ...EXISTING, id: "" }] })],
    ["a role listed twice", () => Response.json({ id: ROOM, guild_id: GUILD, type: 2,
      permission_overwrites: [{ id: MEMBER, ...EXISTING }, { id: GUILD, type: 0, allow: "0", deny: "0" }, { id: GUILD, type: 0, allow: "0", deny: "1024" }] })],
  ];
  for (const [label, room] of rooms) {
    const run = staging(t);
    run.faults.runner = (path) => path === `/channels/${ROOM}` ? room(path) : undefined;
    await run.journal.write({ ...good, original: null });
    assert.equal(await restoredBy(run), false, `restore, ${label}`);
    assert.deepEqual(run.writes, [], `restore, ${label}: nothing written`);
    const fresh = staging(t);
    fresh.faults.runner = run.faults.runner;
    assert.equal((await runCases({ ...fresh, revision: REVISION }))[0]!.case, "preflight", `run, ${label}`);
    assert.deepEqual([fresh.writes, fresh.saved()], [[], null], `run, ${label}: nothing written, no journal`);
  }
});

test("on either revision, a voice answer placing the caller in the room but naming another guild proves no start or refusal", async (t) => {
  for (const guild of ["100000000000000009", undefined]) {
    const run = staging(t);
    run.faults.read = (path) => path === `/guilds/${GUILD}/voice-states/${MEMBER}` ? Response.json({ user_id: MEMBER, guild_id: guild, channel_id: ROOM }) : undefined;
    const receipts = await runCases({ ...run, revision: REVISION });
    const first = receipts.find((receipt) => receipt.ok === false);
    assert.deepEqual([first?.case, first?.outcome], ["present, permitted: play", "unproven"], `guild ${guild}`);
    assert.equal(receipts.filter((receipt) => receipt.outcome === "allowed" || receipt.outcome === "refused").length, 0);
    existing(run);
  }
});

test("receipts carry no ID or answer text, whatever a failed call, parse or Discord error says", async (t) => {
  const leaks: [string, (run: ReturnType<typeof staging>) => Parameters<typeof runCases>[0]["probe"], string][] = [
    ["an answer that is not JSON", () => async () => new Response(`x${ROOM}`).json(), "the call failed"],
    ["a probe error quoting IDs", () => async () => { throw Error(`probe down for ${ROOM} ${MEMBER} ${GUILD}`); }, "the call failed"],
    ["a status that quotes the room", (run) => async (...args: [string, string, string, string]) =>
      ({ ...await run.probe(...args) as object, status: ROOM }), "the probe's answer is malformed"],
  ];
  for (const [label, probe, error] of leaks) {
    const run = staging(t);
    const receipts = await runCases({ ...run, revision: REVISION, probe: probe(run) });
    assert.deepEqual([receipts[0]?.ok, receipts[0]?.error], [false, error], label);
    for (const id of IDS) assert.ok(!JSON.stringify(receipts).includes(id), `${label}: no ID in the receipts`);
    existing(run);
  }
  const quoted = staging(t);
  const discord = { ...quoted.discord, put: async () => { throw Error(`overwrite refused for ${ROOM}`); } };
  const receipts = await runCases({ ...quoted, discord, revision: REVISION, wait: async () => {} });
  assert.ok(receipts.some((receipt) => receipt.error === "the call failed"));
  for (const id of IDS) assert.ok(!JSON.stringify(receipts).includes(id), "a Discord double's error stays out of the receipts");
});

test("restore never reads or writes a room but the fixture's, whatever the journal names and Discord answers", async (t) => {
  const named = (id: string) => (run: ReturnType<typeof staging>) => Response.json({ id, guild_id: GUILD, type: 2,
    permission_overwrites: [{ id: MEMBER, ...run.overwrites.get(`${id === ROOM ? ROOM : OTHER}:${MEMBER}`) }] });
  for (const room of [ROOM, OTHER]) for (const member of [MEMBER, ABSENT]) for (const roomReply of [ROOM, OTHER]) for (const otherReply of [OTHER, ROOM]) {
    const label = `journal ${room === ROOM ? "room" : "other"}/${member === MEMBER ? "member" : "absent"}, room answer names ${roomReply === ROOM ? "room" : "other"}, other answer names ${otherReply === ROOM ? "room" : "other"}`;
    const run = staging(t);
    const denied = { type: 1, allow: EXISTING.allow, deny: String(1n << 10n) };
    run.overwrites.set(`${ROOM}:${MEMBER}`, denied);
    run.overwrites.set(`${OTHER}:${MEMBER}`, denied);
    const reads: string[] = [];
    run.faults.runner = (path) => {
      reads.push(path);
      return path === `/channels/${ROOM}` && roomReply !== ROOM ? named(roomReply)(run) : path === `/channels/${OTHER}` ? named(otherReply)(run) : undefined;
    };
    await run.journal.write({ room, member, original: { allow: EXISTING.allow, deny: EXISTING.deny }, applied: { allow: denied.allow, deny: denied.deny } });
    const intact = room === ROOM && member === MEMBER && roomReply === ROOM;
    assert.equal(await restoredBy(run), intact, label);
    assert.deepEqual(run.overwrites.get(`${OTHER}:${MEMBER}`), denied, `${label}: the other room is untouched`);
    assert.ok(reads.every((path) => !path.includes(OTHER)), `${label}: the other room is never read`);
    assert.deepEqual(run.overwrites.get(`${ROOM}:${MEMBER}`), intact ? { type: 1, ...EXISTING } : denied, label);
    assert.equal(run.saved() === null, intact, `${label}: the journal stays unless restored`);
  }
});

test("restore puts back exactly the snapshot and a retry changes nothing", async (t) => {
  for (const original of [{ allow: EXISTING.allow, deny: EXISTING.deny }, null]) {
    const run = staging(t);
    if (!original) run.overwrites.delete(`${ROOM}:${MEMBER}`);
    await run.journal.write({ room: ROOM, member: MEMBER, original, applied: { allow: "0", deny: String(1n << 20n) } });
    run.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, allow: "0", deny: String(1n << 20n) });
    const kept = { ...run.journal, clear: async () => {} };
    assert.equal(await restoredBy({ ...run, journal: kept }), true);
    assert.deepEqual(run.overwrites.get(`${ROOM}:${MEMBER}`), original ? { type: 1, ...original } : undefined);
    const writes = run.writes.length;
    assert.equal(await restoredBy({ ...run, journal: kept }), true, "a retry with the journal still there");
    assert.equal(await restoredBy(run), true);
    assert.deepEqual([run.writes.length, run.saved()], [writes, null], "the retries wrote nothing and cleared the journal");
    assert.equal(await restoredBy(run), true, "a retry after the journal is cleared");
    assert.equal(run.writes.length, writes);
  }
});

test("the cleanup command restores only the listener the workflow names, and keeps the journal otherwise", async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "b3-cleanup-"));
  t.after(() => import("node:fs/promises").then(({ rm }) => rm(dir, { recursive: true, force: true })));
  const cleanup = async (journal: unknown, member: string | undefined) => {
    const run = staging(t);
    run.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, allow: EXISTING.allow, deny: String(1n << 10n) });
    run.overwrites.set(`${ROOM}:${ABSENT}`, { type: 1, allow: "0", deny: String(1n << 20n) });
    const path = join(dir, `${Math.random()}.json`);
    if (journal) await writeFile(path, JSON.stringify(journal));
    const code = await main("restore", { ADMIN_TOKEN: RUNNER, B3_JOURNAL: path,
      B3_FIXTURE: JSON.stringify({ guild: GUILD, room: ROOM, other: OTHER, ...(member === undefined ? {} : { member }) }) });
    return { code, writes: run.writes, kept: existsSync(path), listener: run.overwrites.get(`${ROOM}:${MEMBER}`),
      other: run.overwrites.get(`${ROOM}:${ABSENT}`) };
  };
  const listener = { room: ROOM, member: MEMBER, original: { allow: EXISTING.allow, deny: EXISTING.deny }, applied: { allow: EXISTING.allow, deny: String(1n << 10n) } };
  const restored = await cleanup(listener, MEMBER);
  assert.deepEqual([restored.code, restored.writes, restored.kept, restored.listener], [0, ["put"], false, EXISTING]);
  for (const [label, journal, member] of [
    ["another member's snapshot", { room: ROOM, member: ABSENT, original: null, applied: null }, MEMBER],
    ["the listener's overwrite changed outside the run", { ...listener, applied: null }, MEMBER],
    ["the listener unknown", listener, undefined],
    ["the listener blank", listener, ""],
    ["another listener named", listener, ABSENT],
  ] as const) {
    const refused = await cleanup(journal, member);
    assert.deepEqual([refused.code, refused.writes, refused.kept], [1, [], true], `${label}: failure, no write, journal kept`);
    assert.equal(refused.other?.deny, String(1n << 20n), `${label}: the other member's overwrite is untouched`);
  }
  for (const [label, member] of [["the listener, who is denied", MEMBER], ["nobody, so the room proves nothing", undefined]] as const) {
    const unproven = await cleanup(null, member);
    assert.deepEqual([unproven.code, unproven.writes], [1, []], `no journal and ${label}: failure, no write`);
  }
});

test("a journal that exists but cannot be read or holds no snapshot fails the restore without writing", async (t) => {
  const run = staging(t);
  const unreadable = { ...run.journal, read: async () => { throw Error("EACCES"); } };
  assert.equal(await restoredBy({ ...run, journal: unreadable }), false);
  assert.deepEqual(run.writes, []);
  const dir = await mkdtemp(join(tmpdir(), "b3-journal-"));
  t.after(() => import("node:fs/promises").then(({ rm }) => rm(dir, { recursive: true, force: true })));
  assert.equal(await fileJournal(join(dir, "missing.json")).read(), null, "no file: nothing to restore");
  for (const value of [false, 0, "", [], {}]) {
    const held = staging(t);
    held.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, allow: EXISTING.allow, deny: String(1n << 10n) });
    await held.journal.write(value);
    assert.equal(await restoredBy(held), false, `journal ${JSON.stringify(value)}`);
    assert.deepEqual([held.writes, held.saved()], [[], value], `journal ${JSON.stringify(value)}: no write, evidence kept`);
  }
  for (const [name, text] of [["torn.json", "{\"room\":"], ["empty.json", "{}"], ["blank.json", ""], ["null.json", "null"],
    ["false.json", "false"], ["zero.json", "0"], ["string.json", "\"\""]]) {
    await writeFile(join(dir, name), text);
    assert.equal(await restoredBy({ ...run, journal: fileJournal(join(dir, name)) }), false, name);
    assert.ok(existsSync(join(dir, name)), `${name}: the journal stays for an operator`);
  }
  assert.deepEqual(run.writes, []);
});

test("the run command sends each call to the probe and passes only when every case answers as its revision should", async (t) => {
  const run = staging(t);
  const discord = globalThis.fetch;
  t.mock.method(globalThis, "fetch", (input: string | URL | Request, init?: RequestInit) =>
    String(input) === "https://probe.example/b3-probe" ? run.call(JSON.parse(String(init?.body))) : discord(input, init));
  const dir = await mkdtemp(join(tmpdir(), "b3-run-"));
  t.after(() => import("node:fs/promises").then(({ rm }) => rm(dir, { recursive: true, force: true })));
  t.mock.method(console, "log", () => {});
  const code = await main("run", { PROBE_URL: "https://probe.example", PROBE_KEY: KEY, B3_REVISION: REVISION, ADMIN_TOKEN: RUNNER,
    B3_JOURNAL: join(dir, "journal.json"), B3_FIXTURE: JSON.stringify(run.fixture) });
  assert.equal(code, 0);
  existing(run);
  assert.ok(!existsSync(join(dir, "journal.json")), "the journal is cleared once the room is restored");
});

test("what the commands print, which the workflow copies into its summary and log, names no ID and quotes no answer", async (t) => {
  const run = staging(t);
  const discord = globalThis.fetch;
  t.mock.method(globalThis, "fetch", (input: string | URL | Request, init?: RequestInit) =>
    String(input) === "https://probe.example/b3-probe" ? Promise.resolve(new Response(`x${ROOM} ${MEMBER}`)) : discord(input, init));
  const printed: string[] = [];
  t.mock.method(console, "log", (line: string) => printed.push(line));
  t.mock.method(console, "error", (line: string) => printed.push(line));
  const dir = await mkdtemp(join(tmpdir(), "b3-print-"));
  t.after(() => import("node:fs/promises").then(({ rm }) => rm(dir, { recursive: true, force: true })));
  const env = { PROBE_URL: "https://probe.example", PROBE_KEY: KEY, B3_REVISION: REVISION, ADMIN_TOKEN: RUNNER, B3_JOURNAL: join(dir, "j.json") };
  assert.equal(await main("run", { ...env, B3_FIXTURE: JSON.stringify(run.fixture) }), 1);
  assert.match(printed.join("\n"), /"error": "the call failed"/);
  existing(run);
  assert.equal(await main("restore", { ...env, B3_FIXTURE: `{"guild":"${GUILD}","room":${ROOM}x}` }), 2, "a malformed fixture is a configuration error");
  assert.equal(await main("restore", { ...env, B3_FIXTURE: JSON.stringify({ guild: GUILD, room: ROOM, member: MEMBER }) }), 2, "cleanup must read both rooms");
  for (const key of ["guild", "room", "other", "member", "absent"]) {
    assert.equal(await main("run", { ...env, B3_FIXTURE: JSON.stringify({ ...run.fixture, [key]: PAST_LAST_ID }) }), 2, `a fixture ${key} past Discord's largest ID`);
  }
  for (const id of IDS) assert.ok(!printed.join("\n").includes(id), "no ID in anything printed");
});

test("the probe answers only an authorized, unexpired POST and isolates the music Worker's keys", async (t) => {
  const body = { action: "play", channel_id: ROOM, member_id: MEMBER, nonce: "0f".repeat(16) };
  const run = staging(t);
  assert.equal((await run.call(body, { key: "ef".repeat(32) })).status, 401);
  assert.equal((await run.call(body, { method: "GET" })).status, 404);
  assert.equal((await run.call(body, { path: "/interactions" })).status, 404);
  assert.equal((await run.call({ ...body, action: "join" })).status, 400);
  for (const input of [null, [], "play", 1]) assert.equal((await run.call(input)).status, 400, `a body of ${JSON.stringify(input)}`);
  assert.equal((await run.call({ ...body, channel_id: PAST_LAST_ID })).status, 400, "a room past Discord's largest ID");
  assert.equal((await run.call({ ...body, nonce: undefined })).status, 400, "an answer can be tied to its call only by a nonce");
  assert.equal((await staging(t, { expires: Date.now() - 1 }).call(body)).status, 404);
  const isolated = probeEnv(run.env as never) as Record<string, unknown>;
  assert.equal(isolated.MUSIC_CONTROL_HMAC, KEY, "a per-run key, never the shared staging one");
  assert.equal(isolated.TWO_BOT, undefined);
  assert.equal(isolated.NNTUNE_API_BASE, "https://b3-offline.nntune.com");
});

type Receipt = Record<string, unknown>;
type Late = Parameters<typeof runCases>[0];
const CONNECT = 1n << 20n;
const LATE = CASES.find(({ late }) => late)!;
const heldCase = (receipts: Receipt[]) => receipts.find(({ case: name }) => String(name).endsWith("while the play waits"));
const noIds = (receipts: unknown, label = "") => { for (const id of IDS) assert.ok(!JSON.stringify(receipts).includes(id), `${label} receipts carry no IDs`); };

test("a denial confirmed while a play waits is refused on the candidate with the queue unchanged, and started stale on the baseline", async (t) => {
  const run = staging(t);
  const answers: Receipt[] = [];
  const receipts = await runCases({ ...run, revision: REVISION, probe: async (...args: [string, string, string, string, boolean?]) => {
    const answer = await run.probe(...args);
    answers.push(answer);
    return answer;
  } });
  const held = heldCase(receipts);
  assert.deepEqual([held?.change, held?.outcome, held?.ok], ["confirmed", REVISION === "candidate" ? "refused" : "stale start", true]);
  type Answer = { hold: string; players: { queued: number }[]; permissions: { missing: string[] } | null; reads: { by: string; read: string; saw?: string }[] };
  const at = answers.findIndex(({ request }) => (request as { hold?: true }).hold);
  const [previous, answer] = [answers[at - 1], answers[at]] as Answer[];
  assert.equal(answer!.hold, "released");
  assert.deepEqual(answer!.players.map(({ queued }) => queued), previous!.players.map(({ queued }) => queued + (REVISION === "candidate" ? 0 : 1)),
    REVISION === "candidate" ? "the refused start leaves the queue as it was" : "the baseline's stale start adds to the queue");
  if (REVISION === "candidate") {
    assert.deepEqual([answer!.reads.map(({ read, saw }) => saw ?? read), answer!.permissions?.missing], [["target", "channel", "guild", "member"], ["connect"]],
      "every read the player made came after the hold and shows the denial");
  }
  existing(run);
  noIds(receipts);
});

test("a move confirmed while a play waits is refused on either revision, and the member is moved back", async (t) => {
  const run = staging(t);
  const receipts = await runCases({ ...run, revision: REVISION, cases: MOVE_CASES });
  assert.deepEqual(receipts.map(({ case: name, outcome, change, ok }) => [name, outcome, change, ok]), [
    ["present, permitted: play", "allowed", undefined, true],
    ["present, moved to the other room while the play waits", "absent", "confirmed", true],
    ["present, permitted: stop", "allowed", undefined, true],
    ["final restore", undefined, undefined, undefined],
  ]);
  assert.deepEqual([run.voice[MEMBER], run.writes, run.saved()], [ROOM, ["move", "move"], null]);
  existing(run);
  noIds(receipts);
});

test("a late change counts only when the run saw it in Discord while the play was held and it lasted through the answer", async (t) => {
  type Run = ReturnType<typeof staging>;
  const releasing = (run: Run, undo: () => void) => ({ control: async (action: string, nonce: string) => {
    if (action === "release") undo();
    return run.control(action, nonce);
  } });
  const controls: [string, typeof CASES, (run: Run) => Partial<Late>][] = [
    ["the probe never holds the play", [CASES[0]!, LATE], (run) => ({ control: async (action: string, nonce: string) =>
      action === "held" ? { held: false } : run.control(action, nonce) })],
    ["the probe never holds the move's play", MOVE_CASES, (run) => ({ control: async (action: string, nonce: string) =>
      action === "held" ? { held: false } : run.control(action, nonce) })],
    ["Discord ignores the denial", [CASES[0]!, LATE], (run) => ({ discord: { ...run.discord, put: async () => {} } })],
    ["Discord ignores the move", MOVE_CASES, (run) => ({ discord: { ...run.discord, move: async () => {} } })],
    ["the denial is undone before the play's last reads", [CASES[0]!, LATE], (run) =>
      releasing(run, () => run.overwrites.set(`${ROOM}:${MEMBER}`, EXISTING))],
    ["the member is back before the play's last reads", MOVE_CASES, (run) => releasing(run, () => { run.voice[MEMBER] = ROOM; })],
    ["the hold expired instead of being released", [CASES[0]!, LATE], (run) => ({ probe: async (...args: [string, string, string, string, boolean?]) =>
      ({ ...await run.probe(...args) as object, ...(args[4] ? { hold: "expired" } : {}) }) })],
  ];
  for (const [label, cases, change] of controls) {
    const run = staging(t);
    const receipts = await runCases({ ...run, revision: REVISION, cases, ...change(run) });
    const held = heldCase(receipts);
    assert.deepEqual([held?.change, held?.outcome, held?.ok], ["unverified", "unverified", false], label);
    assert.deepEqual(named(receipts, "final restore"), { case: "final restore", restored: true }, label);
    assert.ok(receipts.every(({ restored }) => restored !== false), `${label}: nothing is left unreleased`);
    assert.deepEqual(await run.sessions([ROOM, OTHER], "af".repeat(16)), { request: { action: "rooms", channels: [ROOM, OTHER], nonce: "af".repeat(16) },
      rooms: [null, null], players: [{ identity: 1, queued: 0 }] }, `${label}: no session is left`);
    assert.deepEqual([run.voice[MEMBER], run.saved()], [ROOM, null], `${label}: the member is back in the room, the journal cleared`);
    existing(run);
    noIds(receipts, label);
  }
});

test("after a confirmed change, a start on answers that do not show it is a stale start, whichever revision takes it", async (t) => {
  const run = staging(t);
  let held = false;
  // From the hold on, the player's room reads show the overwrite as it was: a player that acts on an earlier answer.
  run.faults.read = (path) => held && path === `/channels/${ROOM}`
    ? Response.json({ id: ROOM, guild_id: GUILD, type: 2, permission_overwrites: [{ id: MEMBER, ...EXISTING }] }) : undefined;
  const receipts = await runCases({ ...run, revision: REVISION, cases: [CASES[0]!, LATE], control: async (action: string, nonce: string) => {
    const answer = await run.control(action, nonce);
    if (action === "held") held = true;
    return answer;
  } });
  const stale = heldCase(receipts);
  assert.deepEqual([stale?.change, stale?.outcome, stale?.ok], ["confirmed", "stale start", REVISION === "baseline"]);
  existing(run);
});

test("a late refusal counts only with every player's queue as it was and the hold released after a confirmed change", () => {
  const answer = { ...refusal(), hold: "released", players: [{ identity: 1, received: [] as string[], queued: 1 }],
    permissions: { missing: ["connect"], overwrite: { allow: "2048", deny: String(CONNECT) } } };
  const seen = { held: true, confirmed: true, kept: true, before: "1" };
  assert.equal(lateOutcome(answer, seen, CONNECT), "refused");
  assert.equal(lateOutcome({ ...answer, players: [{ identity: 1, received: [], queued: 2 }] }, seen, CONNECT), "unproven", "the queue grew");
  assert.equal(lateOutcome({ ...answer, players: [{ identity: 1, received: [], queued: 0 }] }, seen, CONNECT), "unproven", "the queue emptied");
  assert.equal(lateOutcome(answer, { ...seen, before: undefined }, CONNECT), "unproven", "no queue to compare");
  assert.equal(lateOutcome({ ...answer, players: [] }, seen, CONNECT), "unproven", "no player");
  assert.equal(lateOutcome({ ...answer, players: [{ identity: 2, received: [], queued: 1 }] }, seen, CONNECT), "unproven", "a player out of place");
  assert.equal(lateOutcome(answer, seen, 1n << 10n), "unproven", "a refusal for another bit than the run denied");
  for (const missing of ["held", "confirmed", "kept"]) assert.equal(lateOutcome(answer, { ...seen, [missing]: false }, CONNECT), "unverified", missing);
  for (const hold of ["expired", "unused", null, undefined]) assert.equal(lateOutcome({ ...answer, hold } as never, seen, CONNECT), "unverified", `hold ${hold}`);
  assert.equal(lateOutcome({ ...answer, status: 422 }, seen, CONNECT), "unverified", "a play whose lookup ran out under the hold");
  const started = { ...answer, status: 204, received: ["enqueue"] };
  assert.equal(lateOutcome(started, seen, CONNECT), "stale start");
  assert.equal(lateOutcome(started, { ...seen, confirmed: false }, CONNECT), "unverified", "a start after an unconfirmed change is no stale start");
  assert.equal(lateOutcome({ ...started, status: Number(ROOM) }, seen, CONNECT), "unproven", "a malformed answer");
});

test("a late case that fails after its change, or a run cut off mid-move, still leaves the member's overwrite and room as they were", async (t) => {
  for (const cases of [[CASES[0]!, LATE], MOVE_CASES]) {
    const run = staging(t);
    const receipts = await runCases({ ...run, revision: REVISION, cases, probe: async (...args: [string, string, string, string, boolean?]) => {
      const answer = await run.probe(...args);
      if (args[4]) throw Error(`probe down for ${ROOM} ${MEMBER}`);
      return answer;
    } });
    const failed = heldCase(receipts);
    assert.deepEqual([failed?.error, failed?.restored, failed?.ok], ["the call failed", true, false]);
    assert.deepEqual(receipts.slice(-2), [{ case: "final restore", restored: true }, RELEASED]);
    assert.deepEqual([run.voice[MEMBER], run.saved()], [ROOM, null]);
    existing(run);
    noIds(receipts);
  }
  const moved = { room: ROOM, member: MEMBER, original: { allow: EXISTING.allow, deny: EXISTING.deny }, applied: null, moved: OTHER };
  const cut = staging(t);
  cut.voice[MEMBER] = OTHER;
  await cut.journal.write(moved);
  assert.equal(await restoredBy({ ...cut, journal: { ...cut.journal, clear: async () => {} } }), true);
  assert.deepEqual([cut.voice[MEMBER], cut.writes], [ROOM, ["move"]], "the member the run moved is moved back");
  assert.equal(await restoredBy(cut), true, "a retry");
  assert.deepEqual([cut.writes, cut.saved()], [["move"], null], "the retry wrote nothing and cleared the journal");
  for (const where of [THIRD, null]) {
    const run = staging(t);
    run.voice[MEMBER] = where;
    await run.journal.write(moved);
    assert.deepEqual(await restore(run), { restored: false, error: "the listener was moved outside the run, so they were left where they are" });
    assert.deepEqual([run.voice[MEMBER], run.writes], [where, []], `moved to ${where}: left there`);
    assert.notEqual(run.saved(), null, "the journal stays for an operator");
  }
  for (const value of [ROOM, "room", 1, PAST_LAST_ID]) {
    const run = staging(t);
    run.voice[MEMBER] = OTHER;
    await run.journal.write({ ...moved, moved: value });
    assert.deepEqual(await restore(run), { restored: false, error: "the journal is not a snapshot of the fixture room's listener" }, `moved ${value}`);
    assert.deepEqual(run.writes, []);
  }
});

const ROOMS = { guild: GUILD, rooms: [ROOM, OTHER, THIRD], members: [MEMBER, SECOND, THIRD_MEMBER] };
const seated = (run: ReturnType<typeof staging>) => {
  run.voice[SECOND] = OTHER;
  run.voice[THIRD_MEMBER] = THIRD;
  return run;
};
type Players = { players: { identity: number; received: string[]; queued: number }[] };

test("two rooms on a pool of two keep their own players and controls, and a third start is refused without displacing either", async (t) => {
  const run = seated(staging(t, { pool: 2 }));
  const receipts = await runCapacity({ ...run, revision: REVISION, fixture: ROOMS });
  assert.deepEqual(receipts.map(({ case: name, outcome, player, ok }) => [name, outcome, player, ok]), [
    ["room 1, permitted: play", "allowed", 1, true],
    ["room 2, permitted: play", "allowed", 2, true],
    ["room 1: pause", "allowed", 1, true],
    ["room 2: pause", "allowed", 2, true],
    ["room 2's member: resume in room 1", "absent", null, true],
    ["room 3 with both players busy: play", "busy", null, true],
    ["room 1 after the refused start: resume", "allowed", 1, true],
    ["room 2 after the refused start: resume", "allowed", 2, true],
    ["room 1: stop", "allowed", 1, true],
    ["room 2: stop", "allowed", 2, true],
  ]);
  assert.deepEqual(run.writes, [], "the run writes nothing to Discord");
  noIds(receipts);
});

test("capacity fails when a room has no player of its own, a player takes another room's command, or a refused start touches a queue", async (t) => {
  const one = seated(staging(t));
  const small = await runCapacity({ ...one, revision: REVISION, fixture: ROOMS });
  assert.deepEqual([small[1]?.outcome, small[1]?.ok], ["busy", false], "a pool of one refuses the second room");
  const swap = (a: Players) => ({ ...a, players: [{ ...a.players[1]!, identity: 1 }, { ...a.players[0]!, identity: 2 }] });
  const altered: [string, number, (a: Players) => Players][] = [
    ["room 2's play shown on room 1's player", 1, swap],
    ["room 2's pause taken by room 1's player", 3, swap],
    ["the refused start adding to room 1's queue", 5, (a) => ({ ...a, players: a.players.map((p) => p.identity === 1 ? { ...p, queued: p.queued + 1 } : p) })],
    ["the refused start emptying room 2's queue", 5, (a) => ({ ...a, players: a.players.map((p) => p.identity === 2 ? { ...p, queued: 0 } : p) })],
    ["the refused start reaching a player", 5, (a) => ({ ...a, players: a.players.map((p) => p.identity === 1 ? { ...p, received: ["enqueue"] } : p) })],
    ["a player missing from the answer", 2, (a) => ({ ...a, players: a.players.slice(0, 1) })],
  ];
  for (const [label, step, change] of altered) {
    const run = seated(staging(t, { pool: 2 }));
    let calls = 0;
    const receipts = await runCapacity({ ...run, revision: REVISION, fixture: ROOMS, probe: async (...args: [string, string, string, string]) => {
      const answer = await run.probe(...args) as Players;
      return calls++ === step ? change(answer) : answer;
    } });
    assert.deepEqual([receipts[step]?.case, receipts[step]?.ok], [CAPACITY[step]!.name, false], label);
    assert.notEqual(receipts[step]?.outcome, CAPACITY[step]!.expect, label);
  }
  const bad: [string, Record<string, unknown>][] = [["a room twice", { ...ROOMS, rooms: [ROOM, OTHER, ROOM] }], ["two rooms", { ...ROOMS, rooms: [ROOM, OTHER] }],
    ["a member who is a room", { ...ROOMS, members: [MEMBER, SECOND, THIRD] }], ["an unknown room", { ...ROOMS, rooms: [ROOM, OTHER, "200000000000000009"] }],
    ["another guild", { ...ROOMS, guild: "100000000000000009" }]];
  for (const [label, fixture] of bad) {
    const run = seated(staging(t, { pool: 2 }));
    let calls = 0;
    const receipts = await runCapacity({ ...run, revision: REVISION, fixture, probe: async () => { calls++; return {}; } });
    assert.deepEqual([receipts.map(({ case: name }) => name), calls], [["preflight"], 0], label);
  }
  const renamed = seated(staging(t, { pool: 2, name: "TogetherWeOwn" }));
  assert.equal((await runCapacity({ ...renamed, revision: REVISION, fixture: ROOMS }))[0]!.case, "preflight");
});

test("a capacity run cut short still stops every room it started, so the players are free for the next run", async (t) => {
  const run = seated(staging(t, { pool: 2 }));
  let calls = 0;
  const receipts = await runCapacity({ ...run, revision: REVISION, fixture: ROOMS, probe: async (...args: [string, string, string, string]) => {
    if (calls++ === 3) throw Error(`probe down for ${OTHER} ${SECOND}`);
    return run.probe(...args);
  } });
  assert.deepEqual(receipts.slice(3).map(({ case: name, error, restored }) => [name, error ?? restored]),
    [["room 2: pause", "the call failed"], ["final stop: room 1", true], ["final stop: room 2", true]]);
  noIds(receipts);
  const again = await runCapacity({ ...run, revision: REVISION, fixture: ROOMS });
  assert.deepEqual(again.filter(({ ok }) => ok === false), [], "a second run finds both players free");
});

test("the move and capacity commands print synthetic-player receipts that name no ID", async (t) => {
  for (const [mode, fixture, pool] of [["move", null, 1], ["capacity", ROOMS, 2]] as const) {
    const run = seated(staging(t, { pool }));
    const discord = globalThis.fetch;
    t.mock.method(globalThis, "fetch", (input: string | URL | Request, init?: RequestInit) =>
      String(input) === "https://probe.example/b3-probe" ? run.call(JSON.parse(String(init?.body))) : discord(input, init));
    const printed: string[] = [];
    t.mock.method(console, "log", (line: string) => printed.push(line));
    const dir = await mkdtemp(join(tmpdir(), "b3-mode-"));
    t.after(() => import("node:fs/promises").then(({ rm }) => rm(dir, { recursive: true, force: true })));
    const code = await main(mode, { PROBE_URL: "https://probe.example", PROBE_KEY: KEY, B3_REVISION: REVISION, ADMIN_TOKEN: RUNNER,
      B3_JOURNAL: join(dir, "journal.json"), B3_FIXTURE: JSON.stringify(fixture ?? run.fixture) });
    assert.equal(code, 0, mode);
    assert.equal(JSON.parse(printed.join("\n")).player, "synthetic", `${mode}: the receipts say the player was synthetic`);
    noIds(printed, mode);
    assert.equal(run.voice[MEMBER], ROOM);
    existing(run);
  }
});

test("the probe holds only a play, and takes hold requests that name nothing but a nonce and room reads that name only rooms", async (t) => {
  const run = staging(t);
  const body = { action: "resume", channel_id: ROOM, member_id: MEMBER, nonce: "0f".repeat(16) };
  const rooms = { action: "rooms", channels: [ROOM], nonce: "0f".repeat(16) };
  for (const input of [{ ...body, hold: true }, { ...body, action: "play", hold: "yes" }, { ...body, action: "play", hold: false },
    { action: "held", nonce: "0f".repeat(16), channel_id: ROOM }, { action: "release", nonce: "0f" },
    { ...rooms, channels: [] }, { ...rooms, channels: [ROOM, ROOM] }, { ...rooms, channels: [ROOM, OTHER, THIRD, "200000000000000004"] },
    { ...rooms, channels: ROOM }, { ...rooms, channels: [PAST_LAST_ID] }, { ...rooms, member_id: MEMBER }, { ...rooms, nonce: "0f" }]) {
    assert.equal((await run.call(input)).status, 400, JSON.stringify(input));
  }
  assert.deepEqual(await (await run.call({ action: "release", nonce: "0f".repeat(16) })).json(),
    { request: { action: "release", nonce: "0f".repeat(16) }, released: true });
  assert.deepEqual(await (await run.call(rooms)).json(), { request: rooms, rooms: [null], players: [{ identity: 1, queued: 0 }] });
});

test("a member moved, gone or unreadable while the play is held is left where they are, and the run changes nothing", async (t) => {
  const kept = (where: string | null | "unknown") => `presence was ${where === null ? "none" : where === "unknown" ? "unknown" : "elsewhere"} while the play was held, so the run changed nothing`;
  for (const cases of [MOVE_CASES, [CASES[0]!, LATE]]) {
    for (const where of [THIRD, null, "unknown"] as const) {
      const run = staging(t);
      const receipts = await runCases({ ...run, revision: REVISION, cases, control: async (action: string, nonce: string) => {
        const answer = await run.control(action, nonce);
        if (action === "held" && where === "unknown") run.faults.runner = (path) => path.includes("/voice-states/") ? new Response(null, { status: 500 }) : undefined;
        else if (action === "held") run.voice[MEMBER] = where;
        return answer;
      } });
      const held = heldCase(receipts);
      const label = `${cases === MOVE_CASES ? "move" : "denial"}, member ${where}`;
      assert.deepEqual([held?.error, held?.restored, held?.ok], [kept(where), true, false], label);
      assert.deepEqual(run.writes, [], `${label}: nothing written`);
      if (where !== "unknown") assert.equal(run.voice[MEMBER], where, `${label}: the outside change stays`);
      existing(run);
      assert.equal(run.saved(), null, `${label}: nothing of the run's is left to restore`);
      noIds(receipts, label);
    }
  }
});

test("a member moved by someone else after the run's move stays there, and the run claims no restore", async (t) => {
  const run = staging(t);
  const receipts = await runCases({ ...run, revision: REVISION, cases: MOVE_CASES, control: async (action: string, nonce: string) => {
    if (action === "release") run.voice[MEMBER] = THIRD;
    return run.control(action, nonce);
  } });
  const held = heldCase(receipts);
  assert.deepEqual([held?.outcome, held?.restored, held?.restore_error, held?.ok],
    ["unverified", false, "the listener was moved outside the run, so they were left where they are", false]);
  assert.deepEqual([run.voice[MEMBER], run.writes], [THIRD, ["move"]]);
  assert.notEqual(run.saved(), null, "the journal stays for the cleanup step and an operator");
  assert.deepEqual(receipts.slice(-2), [{ case: "final restore", restored: false, error: "the listener was moved outside the run, so they were left where they are" },
    { case: "final stop: room 1", restored: false, error: "presence was elsewhere, so the room's session was left as it is" }]);
  assert.deepEqual((await run.sessions([ROOM, OTHER], "af".repeat(16))).rooms, [1, null], "the session is left for an operator, not stopped from elsewhere");
});

test("a play that started before a failed read still has its player released, so the same fixture runs clean again", async (t) => {
  const run = seated(staging(t, { pool: 2 }));
  let fail = false;
  const receipts = await runCapacity({ ...run, revision: REVISION, fixture: ROOMS, probe: async (...args: [string, string, string, string]) => {
    const answer = await run.probe(...args);
    if (args[0] === "play") fail = true;
    return answer;
  }, discord: { ...run.discord, voice: async (id: string) => {
    if (fail) { fail = false; throw Error(`read failed for ${id}`); }
    return run.discord.voice(id);
  } } });
  assert.deepEqual(receipts.map(({ case: name, error, restored }) => [name, error ?? restored]),
    [["room 1, permitted: play", "presence changed to unknown during the call"], ["final stop: room 1", true]]);
  noIds(receipts);
  const again = await runCapacity({ ...run, revision: REVISION, fixture: ROOMS });
  assert.deepEqual(again.filter(({ ok, restored }) => ok === false || restored === false), [], "the second run on the same fixture is clean");
  assert.equal(again.length, CAPACITY.length, "and needed no final stop");
});

test("a play without an answer the run can trust is left alone and reported, while the rooms the run started are stopped", async (t) => {
  for (const step of [0, 1]) {
    const run = seated(staging(t, { pool: 2 }));
    let calls = 0;
    const stops: string[] = [];
    const receipts = await runCapacity({ ...run, revision: REVISION, fixture: ROOMS, probe: async (...args: [string, string, string, string]) => {
      if (args[0] === "stop") stops.push(args[1]);
      const answer = await run.probe(...args);
      if (calls++ === step) throw Error(`answer lost for ${args[1]}`);
      return answer;
    } });
    assert.deepEqual(receipts.slice(step).map(({ case: name, error, restored }) => [name, error ?? restored]), [
      [CAPACITY[step]!.name, "the call failed"],
      ...(step === 1 ? [["final stop: room 1", true]] : []),
      [`final stop: room ${step + 1}`, "the room's play has no answer the run can trust, so the room was left as it is"],
    ], `play ${step + 1}`);
    assert.deepEqual(stops, step === 1 ? [ROOM] : [], `play ${step + 1}: only a room the run knows it started is stopped`);
    noIds(receipts);
  }
});

test("a final stop counts only when the room's player took it and emptied its queue", async (t) => {
  const altered: [string, (a: Players & { status: number }) => unknown][] = [
    ["the queue left full", (a) => ({ ...a, players: a.players.map((p) => p.received.length ? { ...p, queued: 1 } : p) })],
    ["the stop reaching no player", (a) => ({ ...a, players: a.players.map((p) => ({ ...p, received: [] })) })],
    ["a refused stop", (a) => ({ ...a, status: 403, players: a.players.map((p) => ({ ...p, received: [] })) })],
  ];
  for (const [label, change] of altered) {
    const run = seated(staging(t, { pool: 2 }));
    let calls = 0;
    const receipts = await runCapacity({ ...run, revision: REVISION, fixture: ROOMS, probe: async (...args: [string, string, string, string]) => {
      if (calls++ === 2) throw Error("probe down");
      const answer = await run.probe(...args) as Players & { status: number };
      return args[0] === "stop" ? change(answer) : answer;
    } });
    assert.deepEqual(receipts.slice(-2), [1, 2].map((room) => ({ case: `final stop: room ${room}`, restored: false, error: "the stop was not confirmed" })), label);
  }
});

const BUSY = "a fixture room already has a session or a player holds a queue, so the run touched nothing";
const NOT_OURS = (room: number, sent: string) => `room ${room}'s player is not the one the run started, so ${sent}`;

test("music already playing, in a fixture room or anywhere the pool serves, stops either run before it sends or writes anything", async (t) => {
  const prior: [string, string, string][] = [[ROOM, MEMBER, "runCases"], [ROOM, MEMBER, "runCapacity"], [THIRD, THIRD_MEMBER, "runCases"]];
  for (const [room, member, runner] of prior) {
    const run = seated(staging(t, { pool: 2 }));
    const label = `${runner}, music in ${room === ROOM ? "the fixture room" : "a room the cases never name"}`;
    assert.equal((await run.probe("play", room, member, "ab".repeat(16)) as { status: number }).status, 204, label);
    const read = async () => run.sessions([ROOM, OTHER, THIRD], "ad".repeat(16));
    const found = await read();
    let calls = 0;
    const probe = async (...args: [string, string, string, string]) => (calls++, run.probe(...args));
    const receipts = runner === "runCases" ? await runCases({ ...run, revision: REVISION, probe }) : await runCapacity({ ...run, revision: REVISION, fixture: ROOMS, probe });
    assert.deepEqual(receipts, [{ case: "preflight", ok: false, error: BUSY }], label);
    assert.deepEqual([calls, run.writes, run.saved()], [0, [], null], `${label}: nothing sent, written or journaled`);
    assert.deepEqual(await read(), found, `${label}: the session and every queue are as they were`);
    assert.equal((await run.probe("pause", room, member, "ac".repeat(16)) as { status: number }).status, 204, `${label}: the session still plays`);
    existing(run);
  }
});

test("the run controls and stops only the players it started, and counts a final stop only from the recorded player", async (t) => {
  // Cut off at room 1's pause, with each stop's answer naming the other room's player.
  const run = seated(staging(t, { pool: 2 }));
  const swapped = await runCapacity({ ...run, revision: REVISION, fixture: ROOMS, probe: async (...args: [string, string, string, string]) => {
    if (args[0] === "pause") throw Error("interrupted");
    const answer = await run.probe(...args) as Players;
    return args[0] === "stop" ? { ...answer, players: [{ ...answer.players[1]!, identity: 1 }, { ...answer.players[0]!, identity: 2 }] } : answer;
  } });
  assert.deepEqual(swapped.slice(2).map(({ case: name, error, restored }) => [name, error ?? restored]), [["room 1: pause", "the call failed"],
    ["final stop: room 1", "the stop was not confirmed"], ["final stop: room 2", "the stop was not confirmed"]]);
  noIds(swapped);
  // After both plays the probe reads each room as bound to the other's player: no pause and no stop is sent.
  const crossed = seated(staging(t, { pool: 2 }));
  const sent: string[] = [];
  let plays = 0;
  const receipts = await runCapacity({ ...crossed, revision: REVISION, fixture: ROOMS,
    probe: async (...args: [string, string, string, string]) => (sent.push(args[0]), args[0] === "play" && plays++, crossed.probe(...args)),
    sessions: async (channels: string[], nonce: string) => {
      const answer = await crossed.sessions(channels, nonce) as { rooms: (number | null)[] };
      return plays < 2 ? answer : { ...answer, rooms: answer.rooms.map((identity) => identity && 3 - identity) };
    } });
  assert.deepEqual(receipts.slice(2).map(({ case: name, error, restored }) => [name, error ?? restored]), [
    ["room 1: pause", NOT_OURS(1, "the run sent nothing")],
    ["final stop: room 1", NOT_OURS(1, "the room was left as it is")], ["final stop: room 2", NOT_OURS(2, "the room was left as it is")]]);
  assert.deepEqual(sent, ["play", "play"]);
  noIds(receipts);
});

test("a stop the run cannot confirm keeps its room until the final stop or a read that shows it unbound and empty", async (t) => {
  // The stop happened but its answer shows a queue: the final read finds room 1 unbound and its player empty.
  const shown = seated(staging(t, { pool: 2 }));
  const stops: string[] = [];
  const full = await runCapacity({ ...shown, revision: REVISION, fixture: ROOMS, probe: async (...args: [string, string, string, string]) => {
    const answer = await shown.probe(...args) as Players;
    if (args[0] !== "stop") return answer;
    stops.push(args[1]);
    return stops.length === 1 ? { ...answer, players: answer.players.map((p) => p.received.length ? { ...p, queued: 1 } : p) } : answer;
  } });
  assert.deepEqual([full[8]?.outcome, full[8]?.ok], ["unproven", false]);
  assert.deepEqual(full.slice(10), [{ case: "final stop: room 1", restored: true }, { case: "final stop: room 2", restored: true }]);
  assert.deepEqual(stops, [ROOM, OTHER], "an unbound, empty room needs no second stop");
  // The stop never reached the player and its answer says so: room 1 is still bound to it, so the final stop is sent.
  const lost = seated(staging(t, { pool: 2 }));
  let first = true;
  const kept = await runCapacity({ ...lost, revision: REVISION, fixture: ROOMS, probe: async (...args: [string, string, string, string]) => {
    if (args[0] !== "stop" || args[1] !== ROOM || !first) return lost.probe(...args);
    first = false;
    const answer = await lost.probe("pause", ...args.slice(1) as [string, string, string]) as Players & { request: object };
    return { ...answer, request: { ...answer.request, action: "stop" }, players: answer.players.map((p) => p.received.length ? { ...p, received: ["stop"], queued: 1 } : p) };
  } });
  assert.deepEqual(kept.slice(8).map(({ case: name, ok, restored }) => [name, ok ?? restored]),
    [["room 1: stop", false], ["room 2: stop", true], ["final stop: room 1", true]]);
  assert.equal((await lost.probe("resume", ROOM, MEMBER, "ae".repeat(16)) as { status: number }).status, 404, "room 1's session is gone");
  noIds([full, kept]);
});

test("the hold ends before the play's 3 s lookup deadline, and a late release or a slow change is never evidence and changes nothing late", async (t) => {
  // Released after the hold ran out: the play went on before its deadline, so its answer is no 422 and proves nothing.
  const late = staging(t);
  const answers: { status: number; hold: string; request: { hold?: true } }[] = [];
  let left = Infinity;
  const released = await runCases({ ...late, revision: REVISION, cases: [CASES[0]!, LATE],
    probe: async (...args: [string, string, string, string, boolean?]) => { const answer = await late.probe(...args); answers.push(answer); return answer; },
    control: async (action: string, nonce: string) => {
      if (action === "release") await new Promise((resolve) => setTimeout(resolve, 2_200));
      const answer = await late.control(action, nonce);
      if (action === "held") left = answer.remaining_ms;
      return answer;
    } });
  assert.ok(left > 0 && left <= 2_000, "the probe holds a play for at most 2 s of the lookup's 3 s");
  const answer = answers.find(({ request }) => request.hold);
  assert.deepEqual([answer?.hold, answer?.status === 422], ["expired", false]);
  const held = heldCase(released);
  assert.deepEqual([held?.change, held?.outcome, held?.restored, held?.ok], ["unverified", "unverified", true, false]);
  existing(late);
  // The held answer arrives too late to change Discord before the hold ends: the run writes nothing.
  const slow = staging(t);
  const receipts = await runCases({ ...slow, revision: REVISION, cases: [CASES[0]!, LATE], control: async (action: string, nonce: string) => {
    const answer = await slow.control(action, nonce);
    if (action === "held") await new Promise((resolve) => setTimeout(resolve, 1_600));
    return answer;
  } });
  const missed = heldCase(receipts);
  assert.deepEqual([missed?.error, missed?.restored, missed?.ok], ["the hold ended before the run could change Discord, so the run changed nothing", true, false]);
  assert.deepEqual([slow.writes, slow.saved()], [[], null]);
  existing(slow);
  noIds([released, receipts]);
});

const EMPTY = (channels: string[], nonce: string, pool = 1) => ({ request: { action: "rooms", channels, nonce }, rooms: channels.map(() => null),
  players: Array.from({ length: pool }, (_, at) => ({ identity: at + 1, queued: 0 })) });
const STOP_CASES = [CASES[0]!, CASES[1]!, CASES.find(({ name }) => name === "present, permitted: stop")!, CASES.find(({ name }) => name === "after stop: resume")!];

test("a normal or move run cut off after its play releases its own player, leaving the room empty and the next run clean", async (t) => {
  for (const [mode, cases] of [["run", CASES], ["move", MOVE_CASES]] as const) {
    const run = staging(t);
    let fail = false;
    const receipts = await runCases({ ...run, revision: REVISION, cases, probe: async (...args: [string, string, string, string, boolean?]) => {
      const answer = await run.probe(...args) as { status: number };
      if (args[0] === "play" && answer.status === 204) fail = true;
      return answer;
    }, discord: { ...run.discord, voice: async (id: string) => {
      if (fail) { fail = false; throw Error(`read failed for ${id}`); }
      return run.discord.voice(id);
    } } });
    assert.deepEqual(receipts.map(({ case: name, error, restored }) => [name, error ?? restored]), [
      ["present, permitted: play", "presence changed to unknown during the call"], ["final restore", true], ["final stop: room 1", true]], mode);
    assert.deepEqual(await run.sessions([ROOM, OTHER], "af".repeat(16)), EMPTY([ROOM, OTHER], "af".repeat(16)), `${mode}: the room is empty`);
    const again = await runCases({ ...run, revision: REVISION, cases });
    assert.deepEqual(again.filter(({ ok, restored }) => ok === false || restored === false), [], `${mode}: the next run is clean`);
    assert.equal(again.at(-1)?.case, "final restore", `${mode}: and its own stop needed no final stop`);
    existing(run);
    noIds(receipts, mode);
  }
});

test("a control or stop counts only from the run's own player, and a stop only when it empties the queue, whatever cleanup does after", async (t) => {
  const swap = (a: Players) => ({ ...a, players: [{ ...a.players[1]!, identity: 1 }, { ...a.players[0]!, identity: 2 }] });
  const full = (a: Players) => ({ ...a, players: a.players.map((p) => p.received.length ? { ...p, queued: 1 } : p) });
  for (const [label, action, change, pool, cases] of [["a resume shown on another player", "resume", swap, 2, STOP_CASES], ["a stop shown on another player", "stop", swap, 2, STOP_CASES],
    ["a stop that leaves a queue", "stop", full, 1, STOP_CASES], ["a move run's stop that leaves a queue", "stop", full, 1, MOVE_CASES]] as const) {
    const run = staging(t, { pool });
    const receipts = await runCases({ ...run, revision: REVISION, cases, probe: async (...args: [string, string, string, string, boolean?]) => {
      const answer = await run.probe(...args) as Players;
      return args[0] === action ? change(answer) : answer;
    } });
    const changed = receipts.find((receipt) => receipt.action === action)!;
    assert.deepEqual([changed.outcome, changed.ok], ["unproven", false], label);
    assert.ok(receipts.every(({ restored }) => restored !== false), `${label}: the run's own player is still released`);
    assert.deepEqual(await run.sessions([ROOM, OTHER], "af".repeat(16)), EMPTY([ROOM, OTHER], "af".repeat(16), pool), `${label}: the room is empty`);
    noIds(receipts, label);
  }
});

test("a normal run sends nothing more to a room bound to a player it did not start, and leaves a session it cannot name alone", async (t) => {
  // Once the first play is proven the run's (preflight, the case's check and the proof are the first three reads), the
  // room reads as bound to the other pool player: no later case and no final stop is sent.
  const crossed = staging(t, { pool: 2 });
  const sent: string[] = [];
  let reads = 0;
  const receipts = await runCases({ ...crossed, revision: REVISION, cases: STOP_CASES,
    probe: async (...args: [string, string, string, string, boolean?]) => (sent.push(args[0]), crossed.probe(...args)),
    sessions: async (channels: string[], nonce: string) => {
      const answer = await crossed.sessions(channels, nonce) as { rooms: (number | null)[] };
      return ++reads > 3 ? { ...answer, rooms: answer.rooms.map((identity) => identity && 3 - identity) } : answer;
    } });
  assert.deepEqual(receipts.slice(1).map(({ case: name, error, restored }) => [name, error ?? restored]), [
    [CASES[1]!.name, NOT_OURS(1, "the run sent nothing")], ["final restore", true], ["final stop: room 1", NOT_OURS(1, "the room was left as it is")]]);
  assert.deepEqual(sent, ["play"]);
  // The play's answer is lost: the run cannot name the player it reached, so it reports the room and sends no stop.
  const lost = staging(t);
  const stops: string[] = [];
  const unsure = await runCases({ ...lost, revision: REVISION, cases: STOP_CASES, probe: async (...args: [string, string, string, string, boolean?]) => {
    if (args[0] === "stop") stops.push(args[1]);
    const answer = await lost.probe(...args);
    if (args[0] === "play") throw Error(`answer lost for ${args[1]}`);
    return answer;
  } });
  assert.deepEqual(unsure.map(({ case: name, error, restored }) => [name, error ?? restored]), [[CASES[0]!.name, "the call failed"], ["final restore", true],
    ["final stop: room 1", "the room's play has no answer the run can trust, so the room was left as it is"]]);
  assert.deepEqual([stops, (await lost.sessions([ROOM], "af".repeat(16))).rooms], [[], [1]], "the session is left for an operator");
  existing(lost);
  noIds([receipts, unsure]);
});

/**
 * The commands as the workflow runs them, over `run`. `cutOff` runs one until it sends `action` for the `nth` time and never
 * hears back, as if it were killed there; that call still reaches the probe if it `lands`. `order` keeps what cleanup did.
 */
async function commands(t: TestContext, run: ReturnType<typeof staging>, fixture: object = run.fixture) {
  const dir = await mkdtemp(join(tmpdir(), "b3-command-"));
  t.after(() => import("node:fs/promises").then(({ rm }) => rm(dir, { recursive: true, force: true })));
  const journal = join(dir, "journal.json"), order: string[] = [], printed: string[] = [];
  const discord = globalThis.fetch;
  let headers = {}, reached = async (_: { action: string }) => true;
  t.mock.method(console, "log", (line: string) => printed.push(line));
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request, init: RequestInit = {}) => {
    if (String(input) !== "https://probe.example/b3-probe") {
      if (init.method) order.push(init.method);
      return discord(input, init);
    }
    const body = JSON.parse(String(init.body));
    headers = init.headers!;
    if (!await reached(body)) return new Promise<Response>(() => {});
    const answer = await run.call(body, { headers });
    if (body.action === "end") order.push("end");
    return answer;
  });
  const command = (mode: string, env = {}) => main(mode, { PROBE_URL: "https://probe.example", PROBE_KEY: KEY, B3_REVISION: REVISION, ADMIN_TOKEN: RUNNER,
    B3_JOURNAL: journal, B3_FIXTURE: JSON.stringify(fixture), ...env }, async (ms: number) => { order.push(`wait ${ms}`); });
  const cutOff = async (mode: string, action: string, nth: number, lands: boolean) => {
    let left = nth;
    await new Promise<void>((resolve, reject) => {
      reached = async (body) => {
        if (body.action !== action || --left) return true;
        if (lands) await run.call(body, { headers });
        resolve();
        return false;
      };
      command(mode).then((code) => reject(Error(`${mode} ended with ${code} before it was cut off`)), reject);
    });
    reached = async () => true;
    order.length = 0;
    return headers;
  };
  return { command, cutOff, order, printed, journal };
}
const seen = async (run: ReturnType<typeof staging>) => {
  const { rooms, players } = await run.sessions([ROOM, OTHER, THIRD], "af".repeat(16)) as { rooms: unknown[] } & Players;
  return { rooms, queued: players.map(({ queued }) => queued) };
};

test("the Worker starts on workerd exactly as the workflow uploads it, takes a play and ends its run's session", { timeout: 30_000 }, async (t) => {
  const bundle = await build({ entryPoints: [new URL("../staging/b3-probe.ts", import.meta.url).pathname], bundle: true, write: false, format: "esm",
    platform: "neutral", mainFields: ["module", "main"], conditions: ["workerd", "worker", "browser"], external: ["cloudflare:workers", "node:*"] });
  const discord: Record<string, object> = {
    [`/guilds/${GUILD}/voice-states/${MEMBER}`]: { user_id: MEMBER, guild_id: GUILD, channel_id: ROOM },
    [`/channels/${ROOM}`]: { id: ROOM, guild_id: GUILD, type: 2, permission_overwrites: [] },
    [`/guilds/${GUILD}`]: { id: GUILD, owner_id: "1", roles: [{ id: GUILD, permissions: MUSIC }] },
    [`/guilds/${GUILD}/members/${MEMBER}`]: { user: { id: MEMBER }, roles: [] },
  };
  const object = (className: string) => ({ className, useSQLite: true });
  const mf = new Miniflare(convertV4MiniflareOptions({ modules: true, script: bundle.outputFiles[0]!.text, compatibilityDate: "2026-09-29",
    durableObjects: { CATALOGUE: object("Catalogue"), GUILD_MUSIC: object("GuildMusic"), MUSIC_BOT: object("MusicBot") },
    bindings: { MUSIC_SMOKE_AUTH: KEY, MUSIC_SMOKE_EXPIRES_AT: String(Date.now() + 60_000), MUSIC_GUILD_ID: GUILD, MUSIC_POOL_SIZE: "1", MUSIC_BOT_TOKEN_1: "player-one" },
    outboundService: async (request) => {
      const path = new URL(request.url).pathname.replace("/api/v10", "");
      // Discord may answer the voice read last of those a start makes together; it still counts as asked first.
      if (path.includes("/voice-states/")) await new Promise((resolve) => setTimeout(resolve, 50));
      return discord[path] ? Answer.json(discord[path]) : new Answer(null, { status: 404 });
    } }));
  t.after(() => mf.dispose());
  const run = "ab".repeat(16), nonce = "cd".repeat(16);
  const ask = (body: object, authorization = `Bearer ${KEY}`) => mf.dispatchFetch("https://two-music-staging.example/b3-probe",
    { method: "POST", headers: { authorization, "x-b3-run": run }, body: JSON.stringify(body) });
  assert.equal((await ask({}, "")).status, 401, "what the workflow waits for before it runs the cases");
  const play = await (await ask({ action: "play", channel_id: ROOM, member_id: MEMBER, nonce })).json() as object;
  assert.equal(outcome({ ...play, action: "play" }, 0n, REVISION), "allowed", JSON.stringify(play));
  assert.deepEqual(await (await ask({ action: "end", run, nonce })).json(), { request: { action: "end", run, nonce }, shared: 0, running: 0 });
  assert.deepEqual(await (await ask({ action: "rooms", channels: [ROOM], nonce })).json(), EMPTY([ROOM], nonce));
});

test("cleanup after a killed run ends its sessions before its settings go back, starts nothing later and leaves the next run clean", async (t) => {
  for (const [mode, action, nth, lands, changes] of [["run", "play", 1, true, []], ["run", "release", 1, false, ["PUT"]], ["move", "release", 1, false, ["PATCH"]],
    ["capacity", "play", 2, true, []]] as const) {
    const label = `${mode}, killed at its ${action}`, capacity = mode === "capacity";
    const run = seated(staging(t, { pool: capacity ? 2 : 1 })), { command, cutOff, order, printed, journal } = await commands(t, run, capacity ? ROOMS : run.fixture);
    const headers = await cutOff(mode, action, nth, lands);
    if (lands) assert.deepEqual((await seen(run)).rooms, capacity ? [1, 2, null] : [1, null, null], `${label}: its music plays on`);
    assert.equal(await command("restore"), 0, `${label}: ${printed.at(-1)}`);
    assert.deepEqual(order, ["end", ...changes], label);
    assert.equal(await command("restore"), 0, `${label}: cleanup again`);
    assert.deepEqual(order, ["end", ...changes], `${label}: nothing is left to do`);
    const late = await (await run.call({ action: "play", channel_id: ROOM, member_id: MEMBER, nonce: "ce".repeat(16) }, { headers })).json() as { status: number };
    assert.equal(late.status, 409, `${label}: a play of the killed run that arrives late is refused`);
    assert.deepEqual(await seen(run), { rooms: [null, null, null], queued: capacity ? [0, 0] : [0] }, label);
    assert.deepEqual([run.voice[MEMBER], existsSync(journal), existsSync(`${journal}.run`)], [ROOM, false, false], label);
    existing(run);
    assert.equal(await command(mode), 0, `${label}: the next run is clean`);
    noIds(printed, label);
  }
});

test("cleanup without proof that a killed run's sessions are over fails, touches no one else's music and gives a held play time to run out", async (t) => {
  type Run = ReturnType<typeof staging>;
  const theirs = async (run: Run, action: string) => assert.equal((await run.probe(action, ROOM, SECOND, "ac".repeat(16)) as { status: number }).status, 204);
  const cases: [string, (run: Run, journal: string) => unknown, object, RegExp][] = [
    ["someone queued into its session", (run) => theirs(run, "play"), {}, /also holds someone else's music/],
    ["someone's own session followed its session", async (run) => { await theirs(run, "stop"); await theirs(run, "play"); }, {}, /not known to have started/],
    ["its name is lost", (_, journal) => fs.rmSync(`${journal}.run`), {}, /not known to have started/],
    ["its name is unreadable", (_, journal) => fs.writeFileSync(`${journal}.run`, ""), {}, /name could not be read/],
    ["the cleanup has no access to the probe", () => {}, { PROBE_URL: "", PROBE_KEY: "" }, /no probe to end them/],
    ["the armed window is over", () => {}, { expired: true }, /probe answered 404/],
  ];
  for (const [label, happens, env, says] of cases) {
    const run = staging(t), { command, cutOff, order, printed, journal } = await commands(t, run);
    run.voice[SECOND] = ROOM;
    // The second play is sent with the run's first denial in place.
    await cutOff("run", "play", 2, false);
    await happens(run, journal);
    const before = await seen(run), open = run.env.MUSIC_SMOKE_EXPIRES_AT;
    assert.equal(before.rooms[0], 1, label);
    if ("expired" in env) run.env.MUSIC_SMOKE_EXPIRES_AT = "0";
    assert.equal(await command("restore", env), 1, label);
    run.env.MUSIC_SMOKE_EXPIRES_AT = open;
    assert.match(printed.join("\n"), says, label);
    assert.deepEqual(order.filter((step) => step !== "end"), ["wait 30000", "PUT"], label);
    existing(run);
    assert.deepEqual(await seen(run), before, `${label}: the music is as it was`);
    noIds(printed, label);
  }
});

test("a run touches nothing while an earlier run's record remains, and a journal write cut off midway keeps the last whole one", async (t) => {
  for (const suffix of ["", ".run"]) {
    const run = staging(t), { command, printed, journal } = await commands(t, run);
    await writeFile(`${journal}${suffix}`, "{}");
    let calls = 0;
    const { call } = run;
    run.call = (...args) => (calls++, call(...args));
    assert.equal(await command("run"), 1);
    assert.match(printed.join("\n"), /run restore first/);
    assert.deepEqual([calls, run.writes], [0, []]);
  }
  const { journal } = await commands(t, staging(t)), kept = fileJournal(journal);
  await kept.write({ room: ROOM });
  const cut = t.mock.method(fs.promises, "writeFile", async (path: string) => { fs.writeFileSync(path, "{"); throw Error("cut off"); });
  syncBuiltinESMExports();
  t.after(() => { cut.mock.restore(); syncBuiltinESMExports(); });
  await assert.rejects(kept.write({ room: OTHER }), /cut off/);
  assert.deepEqual(await kept.read(), { room: ROOM });
});

/** One request the case runner made in `step`. `serve` has it answered, and `gone` settles once its process has died. */
type Asked = { step: string; method: string; path: string; serve: () => Promise<Response>; gone: () => Promise<unknown> };
// Stands in for the commands that would leave this machine. `real` runs the program the stub shadows.
const STUB = `#!/bin/bash
real() { PATH=\${PATH#*:} exec "$@"; }
case \${0##*/} in
  sleep) real sleep 0.01 ;;
  curl) case $* in *users/@me*) [[ $(cat) == *listener* ]] && echo '{"id":"${MEMBER}"}' || echo '{"id":"${ABSENT}"}' ;; *) printf 401 ;; esac ;;
  git) case $* in *archive*) real tar -c -C "$RUNNER_TEMP/source" wrangler ;; esac ;;
  python3) case $1 in ../scripts/ci/music_candidate.py) real jq -r --arg name "$2" '.[$name].commit' staging/b3-candidates.json ;; esac ;;
  docker) case $1 in logs) echo '"music listener ready"' ;; esac ;;
  npx) case $* in *MUSIC_POOL_SIZE:0*) echo disarmed ;; *) echo armed
    echo '{"type":"deploy","worker_name":"two-music-staging","targets":["https://two-music-staging.synthetic.workers.dev"]}' > "$WRANGLER_OUTPUT_FILE_PATH" ;; esac >> "$RUNNER_TEMP/deploys" ;;
esac
`;

/**
 * The workflow's own armed and cleanup steps over `run`, started as the Actions runner starts them, with the real case runner
 * in its own process. `asked` sees each request the case runner makes and answers it, at once or when it likes.
 */
async function workflow(t: TestContext, run: ReturnType<typeof staging>, asked: (request: Asked) => Promise<Response>) {
  const dir = await mkdtemp(join(tmpdir(), "b3-steps-")), bin = join(dir, "bin"), started: ChildProcess[] = [];
  const server = createServer((request, response) => {
    void (async () => {
      let body = "";
      for await (const chunk of request) body += chunk;
      const [, step, path] = /^\/(\w+)(\/.*)$/.exec(request.url!)!, method = request.method!;
      const serve = () => path === "/b3-probe" ? run.call(JSON.parse(body), { headers: { "x-b3-run": request.headers["x-b3-run"] } })
        : run.unrecorded(`https://discord.com${path}`, { method, headers: { authorization: request.headers.authorization! }, ...(body ? { body } : {}) });
      const answer = await asked({ step: step!, method, path: path!, serve, gone: () => once(request.socket, "close") });
      response.writeHead(answer.status).end(await answer.text());
    })().catch((error: unknown) => {
      if (!response.headersSent) response.writeHead(500).end(String(error));
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(async () => {
    for (const child of started) child.kill("SIGKILL");
    server.closeAllConnections();
    server.close();
    fs.rmSync(dir, { recursive: true, force: true });
  });
  fs.mkdirSync(join(dir, "source/wrangler"), { recursive: true });
  fs.mkdirSync(bin);
  for (const name of ["sleep", "curl", "git", "python3", "docker", "npm", "npx"]) fs.writeFileSync(join(bin, name), STUB, { mode: 0o755 });
  const source = fs.readFileSync(new URL("../../.github/workflows/music-staging-b3-probe.yml", import.meta.url), "utf8").split(/^      - (?=name: )/m);
  const values: Record<string, string> = { ADMIN_TOKEN: RUNNER, PLAYER_TOKEN: "player-one", LISTENER_TOKEN: "listener", MUSIC_GUILD_ID: GUILD, REVISION, ROOM, OTHER };
  /** Starts a step's script with the environment the workflow gives it. `over` settles with its shell, `closed` with everything it started. */
  const start = (step: "armed" | "cleanup") => {
    const [settings, script] = source[step === "armed" ? 1 : 2]!.split("        run: |\n");
    const given = [...settings!.matchAll(/^          (\w+): (.*)$/gm)].map(([, name, value]) => [name!, values[name!] ?? value!.replace("${{ runner.temp }}", dir)]);
    fs.writeFileSync(join(dir, `${step}.sh`), script!.replace(/^ {10}/gm, ""));
    const route = `const real = fetch; globalThis.fetch = (url, init) => real("http://127.0.0.1:${(server.address() as AddressInfo).port}/${step}" + new URL(url).pathname, init);`;
    const child = spawn("bash", ["-e", join(dir, `${step}.sh`)], { cwd: new URL("..", import.meta.url), stdio: ["ignore", "pipe", "pipe"], env: {
      PATH: `${bin}:${process.env.PATH}`, HOME: dir, TMPDIR: dir, RUNNER_TEMP: dir, GITHUB_SHA: "a".repeat(40), GITHUB_RUN_ID: "1", GITHUB_OUTPUT: join(dir, "output"),
      GITHUB_STEP_SUMMARY: join(dir, "summary"), NODE_OPTIONS: `--import data:text/javascript,${encodeURIComponent(route)}`, ...Object.fromEntries(given) } });
    started.push(child);
    let said = "";
    for (const stream of [child.stdout, child.stderr]) stream.on("data", (chunk) => { said += chunk; });
    const closed = once(child, "close");
    return { child, closed, over: once(child, "exit").then(([code]) => ({ code: code as number | null, said })) };
  };
  /** Cancels a step as the Actions runner does: it signals the step's shell and nothing that shell started. */
  const cancel = async ({ child, over }: ReturnType<typeof start>) => {
    for (const signal of ["SIGINT", "SIGTERM"] as const) child.kill(signal);
    await over;
  };
  return { dir, start, cancel, deploys: () => fs.readFileSync(join(dir, "deploys"), "utf8").trim().split("\n") };
}

/** A promise to wait on and the function that settles it. */
const signal = () => {
  let settle = () => {};
  return { reached: new Promise<void>((resolve) => { settle = resolve; }), settle: () => settle() };
};
const LOOKS = `/api/v10/channels/${ROOM}`;
const listener = (run: ReturnType<typeof staging>) => run.overwrites.get(`${ROOM}:${MEMBER}`);

for (const [label, sends] of [["still to be sent", true], ["already on its way", false]] as const) {
  test(`a cancelled run's case runner outlives its step, and its denial ${label} does not outlive cleanup`, { timeout: 60_000 }, async (t) => {
    const run = staging(t), held = signal(), read = signal(), denied = signal(), cleaned = signal();
    let calls = 0, survivor: Promise<unknown> | undefined;
    const hold = async (gone: () => Promise<unknown>) => {
      survivor = gone();
      held.settle();
      await read.reached;
    };
    const { dir, start, cancel, deploys } = await workflow(t, run, async ({ step, method, path, serve, gone }) => {
      if (step === "armed" && path === "/b3-probe") calls++;
      // The run's last look at the room before its first denial, which is after its ninth probe call, or that denial itself.
      if (step === "armed" && !survivor && (sends ? path === LOOKS && calls === 9 : method === "PUT")) await hold(gone);
      const answer = await serve();
      if (step === "armed" && method === "PUT") {
        denied.settle();
        await cleaned.reached;
      }
      // Cleanup is told what the room held when it asked. If the run can still change the room, it does so before cleanup hears back.
      if (step === "cleanup" && path === LOOKS) {
        read.settle();
        await Promise.race([denied.reached, ...(sends ? [survivor] : [])]);
      }
      return answer;
    });
    const bystanders = [{ B3_JOURNAL: join(dir, "b3-journal.json.other") }, {}].map((env) =>
      spawn(process.execPath, ["-e", "setTimeout(() => {}, 60_000)", "staging/b3-run.mjs", "run"], { env, stdio: "ignore" }));
    t.after(() => bystanders.forEach((child) => child.kill("SIGKILL")));
    const armed = start("armed");
    await held.reached;
    await cancel(armed);
    const { code, said } = await start("cleanup").over;
    cleaned.settle();
    await armed.closed;
    assert.deepEqual([code, listener(run)], [0, EXISTING], said);
    assert.deepEqual([deploys(), (await seen(run)).rooms], [["armed", "disarmed"], [null, null, null]]);
    assert.deepEqual(bystanders.map(({ exitCode, signalCode }) => [exitCode, signalCode]), [[null, null], [null, null]], "no one else's process is stopped");
    for (const step of ["armed", "cleanup"] as const) assert.equal((await start(step).over).code, 0, `the next run's ${step} step`);
    existing(run);
  });
}

test("a cleanup cut off again and again is safe to repeat, and its own leftover runner cannot undo a later change", { timeout: 60_000 }, async (t) => {
  const run = staging(t);
  let reached = signal(), cut = 0;
  const { start, cancel, deploys } = await workflow(t, run, async ({ step, method, path, serve, gone }) => {
    const answer = await serve();
    // The run is cut off with its first denial in place, then two cleanups are, each with the denial just read and not yet undone.
    if (step === "armed" ? method === "PUT" : path === LOOKS && cut < 3) {
      cut++;
      reached.settle();
      await gone();
    }
    return answer;
  });
  for (const step of ["armed", "cleanup", "cleanup"] as const) {
    const running = start(step);
    await reached.reached;
    reached = signal();
    await cancel(running);
    assert.notDeepEqual(listener(run), EXISTING, `cut off in ${step}`);
  }
  const { code, said } = await start("cleanup").over;
  assert.deepEqual([code, listener(run), deploys()], [0, EXISTING, ["armed", "disarmed"]], said);
  assert.deepEqual(run.writes, ["put", "put"], "one denial and one undo, whoever was left running");
});

test("a change Discord never answered is undone if it arrives, and is not reported as restored while it still could", async (t) => {
  const original = { allow: EXISTING.allow, deny: EXISTING.deny }, applied = { allow: EXISTING.allow, deny: String(APP) };
  const saved = (sent: unknown) => ({ room: ROOM, member: MEMBER, original, applied, sent });
  const late = /never answered .* follow docs\/staging-music-b3-probe\.md$/;
  const watch = async (run: ReturnType<typeof staging>, arrives: number) => {
    let waited = 0;
    const result = await restore({ ...run, wait: async () => { if (++waited === arrives) run.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, ...applied }); } });
    return { ...result, waited };
  };
  for (const arrives of [1, 15]) {
    const run = staging(t);
    await run.journal.write(saved(Date.now()));
    assert.deepEqual(await watch(run, arrives), { restored: true, waited: arrives });
    assert.deepEqual([run.writes, run.saved()], [["put"], null]);
    existing(run);
  }
  const run = staging(t);
  await run.journal.write(saved(Date.now()));
  const gaveUp = await watch(run, 0);
  assert.deepEqual([gaveUp.restored, gaveUp.waited, run.writes], [false, 15, []]);
  assert.match(gaveUp.error!, late);
  assert.notEqual(run.saved(), null, "the journal stays, so cleanup can be repeated");
  run.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, ...applied });
  assert.deepEqual(await watch(run, 0), { restored: true, waited: 0 }, "it arrived after all, and the retry undoes it");
  existing(run);
  run.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, ...applied });
  await run.journal.write(saved(Date.now()));
  const cut = (act: typeof run.discord.put | typeof run.discord.move) => async (...change: unknown[]) => { await (act as (...given: unknown[]) => Promise<void>)(...change); throw new Error("cut off"); };
  const cutOff = { ...run.discord, put: cut(run.discord.put), move: cut(run.discord.move) };
  assert.equal((await restore({ ...run, discord: cutOff })).restored, false);
  assert.deepEqual(await watch(run, 0), { restored: true, waited: 0 }, "the retry knows that the change arrived and was undone");
  existing(run);
  run.voice[MEMBER] = OTHER;
  await run.journal.write({ ...saved(Date.now()), applied: null, moved: OTHER });
  assert.equal((await restore({ ...run, discord: cutOff })).restored, false);
  assert.deepEqual(await watch(run, 0), { restored: true, waited: 0 }, "and so for a move");
  assert.equal(run.voice[MEMBER], ROOM);
  // Someone else's change shows first and is put back. It is not the run's, which can still arrive.
  for (const [journal, change, back] of [
    [saved(Date.now()), () => { run.overwrites.set(`${ROOM}:${MEMBER}`, { type: 1, allow: EXISTING.allow, deny: String(CONNECT) }); }, () => { run.overwrites.set(`${ROOM}:${MEMBER}`, EXISTING); }],
    [{ ...saved(Date.now()), applied: null, moved: OTHER }, () => { run.voice[MEMBER] = THIRD; }, () => { run.voice[MEMBER] = ROOM; }],
  ] as const) {
    await run.journal.write(journal);
    change();
    const read = <T extends unknown[], R>(call: (...given: T) => Promise<R>) => async (...given: T) => { const answer = await call(...given); back(); return answer; };
    const brief = { ...run.discord, channel: read(run.discord.channel), voice: read(run.discord.voice) };
    const result = await restore({ ...run, discord: brief, wait: async () => {} });
    assert.equal(result.restored, false);
    assert.match(result.error!, late);
    assert.notEqual(run.saved(), null);
    existing(run);
  }
  await run.journal.write(saved(Date.now() - 5 * 60_000));
  assert.deepEqual([await watch(run, 0), run.saved()], [{ restored: true, waited: 0 }, null], "too old to arrive");
  for (const sent of [-1, "0", Number.NaN]) {
    await run.journal.write(saved(sent));
    assert.equal((await watch(run, 0)).error, "the journal is not a snapshot of the fixture room's listener", `sent ${sent}`);
  }
  // Only an answer from Discord itself settles a write: a refusal does, an error on the way does not.
  for (const [status, settled] of [[403, true], [503, false]] as const) {
    const refused = staging(t);
    const discord = discordClient(RUNNER, GUILD, async (url, init) => init?.method === "PUT" ? new Response(null, { status }) : refused.unrecorded(url, init));
    const receipts = await runCases({ ...refused, discord, revision: REVISION, wait: async () => {} });
    const failed = receipts.find(({ ok }) => ok === false);
    assert.deepEqual([failed?.error, failed?.restored, refused.saved() === null], [`overwrite refused (${status})`, settled, settled]);
    if (!settled) assert.match(String(failed?.restore_error), late);
    existing(refused);
  }
});

test("a listener already denied stops a run before it changes or plays anything, and stays denied until someone who knows the setting undoes it", async (t) => {
  const says = /the listener is already denied what the cases deny.*follow docs\/staging-music-b3-probe\.md/;
  assert.ok(existsSync(new URL("../../docs/staging-music-b3-probe.md", import.meta.url)), "the guidance every such failure names");
  for (const mode of ["run", "move"]) for (const bit of [1n << 10n, CONNECT, APP]) {
    const run = staging(t), { command, order, printed, journal } = await commands(t, run), denied = { type: 1, allow: "0", deny: String(bit | 1n << 13n) };
    run.overwrites.set(`${ROOM}:${MEMBER}`, denied);
    assert.deepEqual([await command(mode), await command("restore")], [1, 1], `${mode}, bit ${bit}`);
    assert.deepEqual(JSON.parse(printed[0]!).receipts.map(({ case: name }: Receipt) => name), ["preflight", "final sessions"], "no case ran");
    for (const line of [printed[0]!, printed.at(-1)!]) assert.match(line, says);
    assert.deepEqual([run.writes, order, listener(run), existsSync(journal)], [[], ["end"], denied, false], "nothing is changed");
    noIds(printed);
  }
  // The runner is lost with the journal and the denial in place. What the room was is known only from the line the run printed.
  const run = staging(t), { command, cutOff, printed, journal } = await commands(t, run), noted = t.mock.method(console, "error", () => {});
  const { "x-b3-run": lost } = await cutOff("run", "play", 2, false) as Record<string, string>;
  for (const path of [journal, `${journal}.run`]) fs.rmSync(path);
  await run.call({ action: "end", run: lost, nonce: "ad".repeat(16) });
  const [, allow, deny] = /before the run: allow (\d+), deny (\d+)$/.exec(String(noted.mock.calls[0]!.arguments[0]))!;
  assert.equal(await command("run"), 1);
  assert.match(printed.at(-1)!, says);
  const { type: _, ...applied } = listener(run)!;
  await writeFile(journal, JSON.stringify({ room: ROOM, member: MEMBER, original: { allow, deny }, applied }));
  assert.deepEqual([await command("restore"), listener(run)], [0, EXISTING]);
  assert.equal(await command("run"), 0, "the next run is clean");
});
