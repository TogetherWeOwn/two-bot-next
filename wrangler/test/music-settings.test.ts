import assert from "node:assert/strict";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { GuildMusic, LEASE_MS, RESUME_STALE_MS, SETTINGS_ROUTE, type MusicEnv } from "../src/music/guild.ts";
import { MusicControl } from "../src/music/index.ts";
import { PLAY_ROUTE, SESSION_ROUTE } from "../src/music/control.ts";
import { forwardControl } from "../src/music-bridge.ts";
import { discordAnswer } from "./fixtures/music-discord.ts";

const GUILD = "100000000000000001";
const KEY = Buffer.alloc(32, 7);
const NOW = 1_800_000_000;
const TARGET = "/internal/settings";

function signed(body: string, { target = TARGET, time = NOW, key = KEY } = {}) {
  const nonce = randomBytes(16);
  const number = (value: number) => {
    const bytes = Buffer.alloc(8);
    bytes.writeBigUInt64BE(BigInt(value));
    return bytes;
  };
  const mac = createHmac("sha256", key).update("two-music-control-v1\x01");
  for (const field of ["POST", target]) mac.update(number(Buffer.byteLength(field))).update(field);
  mac.update(createHash("sha256").update(body).digest()).update(number(time)).update(nonce);
  return new Request(`https://two-music.internal${target}`, {
    method: "POST", body,
    headers: { "x-music-timestamp": String(time), "x-music-nonce": nonce.toString("hex"), "x-music-signature": mac.digest("hex") },
  });
}

function setup(t: TestContext, overrides: Partial<MusicEnv> = {}, { legacyRadio = false, now = () => NOW * 1000, shared = undefined as DatabaseSync | undefined } = {}) {
  const db = shared ?? new DatabaseSync(":memory:");
  if (legacyRadio) db.exec("CREATE TABLE settings (id INTEGER PRIMARY KEY, autoplay INTEGER NOT NULL, accent TEXT NOT NULL); INSERT INTO settings VALUES (1, 1, 'cover')");
  if (!shared) {
    t.after(() => db.close());
    t.mock.method(Date, "now", now);
  }
  const storage = {
    sql: { exec: (query: string, ...args: (string | number | null)[]) => {
      const rows = db.prepare(query).all(...args);
      return { toArray: () => rows, one: () => rows[0] };
    } },
    transactionSync: <T>(run: () => T) => run(),
    getAlarm: async () => null,
    setAlarm: async () => {},
  };
  const env = {
    MUSIC_GUILD_ID: GUILD, MUSIC_CONTROL_HMAC: KEY.toString("hex"),
    GUILD_MUSIC: { idFromName: (name: string) => ({ name }) },
    ...overrides,
  } as unknown as MusicEnv;
  const id = { equals: (other: { name: string }) => other.name === GUILD };
  return new GuildMusic({ storage, id } as unknown as DurableObjectState, env);
}

test("signed play admits one channel lease and passes only track metadata and the live requester to it", async (t) => {
  const channel_id = "200000000000000001", member_id = "300000000000000001";
  const recording_mbid = "10000000-0000-4000-8000-000000000001", expires_at_ms = NOW * 1000 + 50_000;
  const args = { guild_id: GUILD, channel_id, member_id, recording_mbid, expires_at_ms };
  const calls: unknown[] = [];
  let outcome: number | "already_queued" = 204;
  const music = setup(t, {
    MUSIC_POOL_SIZE: "1", NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com",
    NNTUNE_API_KEY: "ntk_fixture", MUSIC_BOT_TOKEN_1: "token-1", MUSIC_BOT: { getByName: (name: string) => ({
      enqueue: (...args: unknown[]) => (calls.push([name, ...args]), outcome),
    }) } as never,
  });
  t.mock.method(globalThis, "fetch", async (url: URL) => {
    const answer = discordAnswer(url, { guild: GUILD, voice: { [member_id]: channel_id } });
    if (answer) return answer;
    assert.equal(url.href, `https://api.nntune.com/v1/tracks/${recording_mbid}`);
    return Response.json({ mbid: recording_mbid, title: "Title", artist: "Artist", duration_ms: 1000 });
  });
  const play = (body: object, key = KEY) => signed(JSON.stringify(body), { target: PLAY_ROUTE, key });
  const request = play(args);
  assert.equal((await music.fetch(play(args, Buffer.alloc(32)))).status, 401);
  assert.equal((await music.fetch(play({ ...args, expires_at_ms: NOW * 1000 }))).status, 408);
  assert.equal((await music.fetch(play({ ...args, expires_at_ms: expires_at_ms + 1 }))).status, 400);
  assert.equal((await music.fetch(play({ ...args, guild_id: channel_id }))).status, 400);
  const replay = request.clone();
  assert.equal((await music.fetch(request)).status, 204);
  assert.equal((await music.fetch(replay)).status, 401);
  assert.equal((await music.fetch(play({ ...args, play_next: "yes" }))).status, 400);
  assert.equal((await music.fetch(play({ ...args, play_next: true }))).status, 204);
  outcome = "already_queued";
  for (const next of [false, true]) {
    const response = await music.fetch(play({ ...args, play_next: next }));
    assert.equal(response.status, 200);
    assert.equal(response.headers.get("cache-control"), "no-store");
    assert.equal(await response.text(), '{"kind":"already_queued"}');
  }
  outcome = 409;
  const refused = await music.fetch(play(args));
  assert.equal(refused.status, 409);
  assert.equal(await refused.text(), "");
  assert.deepEqual(calls, [false, true, false, true, false].map((next) => [`${GUILD}:1`, {
    guild: GUILD, channel: channel_id, identity: 1, epoch: 1 }, member_id, recording_mbid, 1000, expires_at_ms, next, undefined, undefined, undefined]));
});

function playFixture(t: TestContext) {
  const first = "200000000000000001", second = "200000000000000002", third = "200000000000000003";
  const recording_mbid = "10000000-0000-4000-8000-000000000001";
  const member_id = "300000000000000001";
  let now = NOW * 1000;
  let enqueueStatus: number | "queue_full" = 204;
  let stopConfirmed = false;
  const enqueue = t.mock.fn((_room: { identity: number; epoch: number }, ..._song: unknown[]) => enqueueStatus);
  const stop = t.mock.fn((_epoch: number) => stopConfirmed);
  const database = new DatabaseSync(":memory:");
  t.after(() => database.close());
  t.mock.method(Date, "now", () => now);
  const build = () => setup(t, {
    MUSIC_POOL_SIZE: "2", NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com",
    NNTUNE_API_KEY: "ntk_fixture", MUSIC_BOT_TOKEN_1: "token-1", MUSIC_BOT_TOKEN_2: "token-2", MUSIC_BOT: { getByName: () => ({ enqueue, stopAndConfirm: stop }) } as never,
  }, { shared: database });
  let music = build();
  const env = (music as unknown as { env: MusicEnv }).env;
  const control = new MusicControl({} as ExecutionContext, {
    MUSIC_GUILD_ID: GUILD, GUILD_MUSIC: { getByName: () => music },
  } as never);
  const metadata = t.mock.fn<(url: URL, init: RequestInit) => Promise<Response>>(async () =>
    Response.json({ mbid: recording_mbid, title: "Title", artist: "Artist", duration_ms: 1000 }));
  const voice: Record<string, string> = {};
  t.mock.method(globalThis, "fetch", async (url: URL, init: RequestInit) => {
    const answer = discordAnswer(url, { guild: GUILD, voice });
    if (answer) return answer;
    assert.equal(new URL(url).origin, "https://api.nntune.com");
    return metadata(url, init);
  });
  const play = (channel_id: string, play_next = false, key = KEY, live = false, live_limit?: number) => {
    voice[member_id] = channel_id;
    const body = JSON.stringify({ guild_id: GUILD, channel_id, member_id, recording_mbid, play_next, expires_at_ms: now + 50_000,
      ...(live && { live }), ...(live_limit !== undefined && { live_limit }) });
    const request = signed(body, { key, target: PLAY_ROUTE, time: Math.floor(now / 1000) });
    return forwardControl(request, control as unknown as Fetcher, "https://two-music.internal");
  };
  return { first, second, third, play, enqueue, stop, env, metadata, guild: () => music,
    restart: () => { music = build(); },
    advance: (ms: number) => { now += ms; },
    setEnqueueStatus: (status: number | "queue_full") => { enqueueStatus = status; },
    confirmStop: () => { stopConfirmed = true; },
  };
}

test("the signed relay distinguishes an unverified start from a music outage", async (t) => {
  const { first, play, setEnqueueStatus } = playFixture(t);
  const fixture = globalThis.fetch;
  globalThis.fetch = (async (input: string | URL, init?: RequestInit) => String(input).endsWith(`/channels/${first}`)
    ? new Response(null, { status: 429 }) : fixture(input, init)) as typeof fetch;
  const refused = await play(first);
  assert.equal(refused.status, 503);
  assert.equal(refused.headers.get("x-music-permission"), "unverified");
  globalThis.fetch = fixture;
  setEnqueueStatus(503);
  const outage = await play(first);
  assert.equal(outage.status, 503);
  assert.equal(outage.headers.get("x-music-permission"), null);
});

test("a play tells the player how many saved songs of its channel still have to come back, and for how long", async (t) => {
  const { first, second, play, enqueue, guild, advance } = playFixture(t);
  const told = async (channel: string) => (assert.equal((await play(channel)).status, 204), enqueue.mock.calls.at(-1)!.arguments[8]);
  const replaced = async (epoch: number, opened_ms: number, queue: object) => {
    await guild().saveResume(1, epoch, JSON.stringify({ opened_ms, queue }));
    await guild().interruptResume(1, epoch);
    await guild().release(1, epoch);
  };
  assert.equal(await told(first), undefined);
  await guild().saveResume(1, 1, JSON.stringify({ opened_ms: 7, queue: { current: {}, upcoming: [{}] } }));
  assert.equal(await told(first), undefined, "the save of a live player is not waiting");
  await replaced(1, 7, { current: {}, upcoming: [{}, {}] });
  const ms = RESUME_STALE_MS + 60_000;
  assert.deepEqual(await told(first), { saves: [[7, 3]], ms });
  assert.equal(await told(second), undefined);
  advance(10_000);
  assert.deepEqual(await told(first), { saves: [[7, 3]], ms: ms - 10_000 });
  await replaced(2, 8, { current: null, upcoming: [{}] });
  assert.deepEqual(await told(first), { saves: [[7, 3], [8, 1]], ms }, "a second player ended before the first save came back");
  await replaced(3, 8, { current: {}, upcoming: [{}] });
  assert.deepEqual(await told(first), { saves: [[7, 3], [8, 2]], ms }, "the third player had brought the second save back");
});

test("a saves table from an earlier revision gains its later column, and its saves still count", async (t) => {
  const db = new DatabaseSync(":memory:"), channel = "200000000000000001";
  t.after(() => db.close());
  db.exec(`CREATE TABLE resume (identity INTEGER NOT NULL, epoch INTEGER NOT NULL, channel TEXT NOT NULL, state TEXT,
    saved INTEGER NOT NULL, interrupted INTEGER, ended INTEGER, due INTEGER, restored INTEGER, PRIMARY KEY (identity, epoch))`);
  const now = Date.now(), waits = db.prepare("INSERT INTO resume VALUES (3, ?, ?, ?, ?, 1, ?, ?, NULL)");
  for (const opened_ms of [7, 8]) waits.run(opened_ms, channel, JSON.stringify({ opened_ms }), now, now, now + 60_000);
  const music = setup(t, { MUSIC_POOL_SIZE: "3" }, { shared: db });
  const { identity, epoch } = await music.lease(GUILD, channel) as { identity: number; epoch: number };
  await music.saveResume(identity, epoch, JSON.stringify({ opened_ms: 9 }), [7]);
  await music.interruptResume(identity, epoch);
  await music.release(identity, epoch);
  const left = db.prepare("SELECT json_extract(state, '$.opened_ms') AS opened FROM resume WHERE due IS NOT NULL ORDER BY opened").all();
  assert.deepEqual(left.map((row) => row.opened), [8, 9]);
});

test("a full queue is told apart from every other refusal, which stays an empty 409", async (t) => {
  const { first, play, setEnqueueStatus } = playFixture(t);
  setEnqueueStatus("queue_full");
  const full = await play(first);
  assert.deepEqual([full.status, await full.text()], [200, '{"kind":"queue_full"}']);
  setEnqueueStatus(409);
  const refused = await play(first);
  assert.deepEqual([refused.status, await refused.text()], [409, ""]);
});

test("a live play asks NNTune first and answers only fixed kinds", async (t) => {
  const { first, play, enqueue, stop, metadata } = playFixture(t);
  const mbid = "10000000-0000-4000-8000-000000000001";
  const track = { id: mbid, title: "Title", artist: "Artist", album: "Album", art_url: "https://art.example/a", duration_ms: 2000 };
  const answer = (status: number, body: object = {}) => metadata.mock.mockImplementationOnce(async (url: URL, init: RequestInit) => {
    assert.equal(url.href, "https://api.nntune.com/v1/live-requests");
    assert.equal(init.body, JSON.stringify({ mbid }));
    return Response.json(body, { status });
  });
  const kind = async (response: Response) => (assert.equal(response.status, 200), await response.json());
  answer(200, { status: "not_available" });
  assert.deepEqual(await kind(await play(first, false, KEY, true)), { kind: "not_available" });
  answer(404);
  assert.deepEqual(await kind(await play(first, false, KEY, true)), { kind: "not_available" });
  answer(402, { error: { code: "plan_limit" } });
  assert.deepEqual(await kind(await play(first, false, KEY, true)), { kind: "request_limit" });
  for (const status of [429, 500, 503]) {
    answer(status);
    assert.equal((await play(first, false, KEY, true)).status, 503);
  }
  metadata.mock.mockImplementationOnce(async () => { throw new DOMException("timed out", "TimeoutError"); });
  assert.equal((await play(first, false, KEY, true)).status, 503, "an NNTune timeout is the same 503");
  assert.equal(enqueue.mock.callCount(), 0);
  answer(200, { status: "live", request_id: "r", track });
  assert.deepEqual(await kind(await play(first, false, KEY, true)), { kind: "live_started" });
  assert.deepEqual(enqueue.mock.calls[0]!.arguments.slice(2, 4), [mbid, 2000]);
  assert.deepEqual(enqueue.mock.calls[0]!.arguments[7], { title: "Title", artist: "Artist", release: "Album", art_url: "https://art.example/a" });
  answer(200, { status: "available", track });
  assert.equal((await play(first, false, KEY, true)).status, 204);
  assert.equal(enqueue.mock.calls[1]!.arguments[7], undefined);
  // NNTune sends duration_ms: null when it does not know it; the metadata route supplies it.
  const unknown = { ...track, duration_ms: null };
  answer(200, { status: "available", track: unknown });
  // The call after the live request: Once impls registered together would share one call index.
  const then = (impl: () => Promise<Response>) => metadata.mock.mockImplementationOnce(impl, metadata.mock.callCount() + 1);
  then(async () => Response.json({ mbid, title: "Title", artist: "Artist", duration_ms: 3000 }));
  assert.equal((await play(first, false, KEY, true)).status, 204);
  assert.equal(enqueue.mock.calls[2]!.arguments[3], 3000);
  answer(200, { status: "live", track: unknown });
  then(async () => new Response(null, { status: 404 }));
  assert.equal((await play(first, false, KEY, true)).status, 422, "no duration anywhere plays nothing");
  answer(200, { status: "live", track: { ...track, duration_ms: 0 } });
  assert.equal((await play(first, false, KEY, true)).status, 503, "a zero duration is malformed");
  assert.equal(stop.mock.callCount(), 0);
});

test("a live play keeps NNTune's own answer when it takes up to 15 s", async (t) => {
  const { first, play, metadata } = playFixture(t);
  const budgets = new WeakMap<AbortSignal, number>();
  const timeout = AbortSignal.timeout.bind(AbortSignal);
  t.mock.method(AbortSignal, "timeout", (ms: number) => {
    const signal = timeout(ms);
    budgets.set(signal, ms);
    return signal;
  });
  const answerAfter = (ms: number) => metadata.mock.mockImplementationOnce(async (_url: URL, init: RequestInit) => {
    if (ms >= budgets.get(init.signal!)!) throw new DOMException("timed out", "TimeoutError");
    return Response.json({ status: "not_available" });
  });
  answerAfter(12_800);
  const slow = await play(first, false, KEY, true);
  assert.equal(slow.status, 200);
  assert.deepEqual(await slow.json(), { kind: "not_available" });
  answerAfter(15_000);
  assert.equal((await play(first, false, KEY, true)).status, 503);
});

test("a live play with every player busy never spends an NNTune request", async (t) => {
  const { first, second, third, play, enqueue, metadata } = playFixture(t);
  assert.equal((await play(first)).status, 204);
  assert.equal((await play(second)).status, 204);
  const requests = () => metadata.mock.calls.filter((call) => String((call.arguments[0] as URL).href).endsWith("/v1/live-requests")).length;
  const response = await play(third, false, KEY, true);
  assert.equal(await response.text(), '{"kind":"pool_busy"}');
  assert.equal(requests(), 0);
  assert.equal(enqueue.mock.callCount(), 2);
});

test("a member can start more live plays in a UTC day than the retired cap of ten, with or without live_limit", async (t) => {
  const { first, play, metadata } = playFixture(t);
  const mbid = "10000000-0000-4000-8000-000000000001";
  metadata.mock.mockImplementation(async () => Response.json({ status: "live", track: { id: mbid, title: "Title", artist: "Artist", duration_ms: 2000 } }));
  for (let n = 0; n < 12; n++) {
    const response = await play(first, false, KEY, true, n % 2 ? 1 : undefined);
    assert.equal(((await response.json()) as { kind: string }).kind, "live_started", `live play ${n + 1}`);
  }
});

test("the signed play relay returns only a fixed capacity outcome for a full pool", async (t) => {
  const { first, second, third, play, enqueue, stop } = playFixture(t);
  assert.equal((await play(first)).status, 204);
  assert.equal((await play(second)).status, 204);
  assert.equal((await play(third, false, Buffer.alloc(32))).status, 401);
  for (const next of [false, true]) {
    const response = await play(third, next);
    assert.equal(response.status, 200);
    assert.equal(response.headers.get("cache-control"), "no-store");
    assert.equal(await response.text(), '{"kind":"pool_busy"}');
  }
  assert.equal(enqueue.mock.callCount(), 2);
  assert.equal(stop.mock.callCount(), 0);
  assert.equal((await play(first, true)).status, 204);
  assert.deepEqual(enqueue.mock.calls[2]!.arguments[0], enqueue.mock.calls[0]!.arguments[0]);
});

test("the signed play relay preserves lease fences when a slot is stale or draining", async (t) => {
  const { first, second, third, play, enqueue, stop, env, advance, confirmStop } = playFixture(t);
  assert.equal((await play(first)).status, 204);
  advance(1_000);
  assert.equal((await play(second)).status, 204);
  env.MUSIC_POOL_SIZE = "1";
  const draining = await play(second);
  assert.equal(draining.status, 409);
  assert.equal(await draining.text(), "");
  env.MUSIC_POOL_SIZE = "2";
  advance(LEASE_MS - 1_000);
  const stale = await play(third);
  assert.equal(stale.status, 409);
  assert.equal(await stale.text(), "");
  assert.deepEqual(stop.mock.calls.map((call) => call.arguments), [[1]]);
  assert.equal(enqueue.mock.callCount(), 2);
  confirmStop();
  advance(60_000);
  assert.equal((await play(third)).status, 204);
  assert.deepEqual(enqueue.mock.calls[2]!.arguments[0], { guild: GUILD, channel: third, identity: 1, epoch: 2 });
});

test("the signed play relay keeps queue conflicts, upstream failures and disabled playback distinct from capacity", async (t) => {
  const { first, second, third, play, enqueue, env, metadata, setEnqueueStatus } = playFixture(t);
  assert.equal((await play(first)).status, 204);
  assert.equal((await play(second)).status, 204);
  for (const status of [409, 503]) {
    setEnqueueStatus(status);
    const response = await play(first, true);
    assert.equal(response.status, status);
    assert.equal(await response.text(), "");
  }
  metadata.mock.mockImplementationOnce(async () => new Response(null, { status: 429 }));
  assert.equal((await play(third)).status, 422);
  metadata.mock.mockImplementationOnce(async () => { throw Error("fixture upstream unavailable"); });
  assert.equal((await play(third)).status, 503);
  env.MUSIC_POOL_SIZE = "0";
  assert.equal((await play(third)).status, 503);
  assert.equal(enqueue.mock.callCount(), 4);
});

test("a signed staff change is applied once; unsigned, stale and malformed ones never write", async (t) => {
  const music = setup(t);
  const body = JSON.stringify({ guild_id: GUILD, autoplay: true });
  const once = signed(body);
  const replay = once.clone();
  assert.deepEqual(await (await music.fetch(once)).json(), { autoplay: true, accent: "cover" });
  assert.equal((await music.fetch(replay)).status, 401, "a nonce is claimed once");
  const off = await music.fetch(signed(JSON.stringify({ guild_id: GUILD, accent: "off" })));
  assert.deepEqual(await off.json(), { autoplay: true, accent: "off" });
  await music.updateSettings(GUILD, { autoplay_mode: "off", accent: "cover" });
  const refused = [
    [signed(body, { key: Buffer.alloc(32, 8) }), 401],
    [signed(body, { time: NOW - 61 }), 401],
    [new Request(`https://two-music.internal${TARGET}`, { method: "POST", body }), 401],
    [signed(JSON.stringify({ guild_id: GUILD })), 400],
    [signed(JSON.stringify({ guild_id: GUILD, autoplay: "yes" })), 400],
    [signed(JSON.stringify({ guild_id: GUILD, accent: "red" })), 400],
    [signed(JSON.stringify({ guild_id: "100000000000000002", autoplay: true })), 400],
    [signed(JSON.stringify([GUILD, true])), 400],
    [signed(`{"guild_id":"${GUILD}","autoplay":true,"autoplay":false}`), 400],
    [signed(`{"guild_id":"${GUILD}","auto\\u0070lay":true}`), 400],
    [signed(`{"autoplay":true,"guild_id":"${GUILD}"}`), 400],
    [signed(body, { target: `${TARGET}?` }), 404],
    [signed(`\ufeff${body}`), 400],
    [signed(body, { target: "/internal/search" }), 404],
  ] as const;
  for (const [request, status] of refused) {
    assert.equal((await music.fetch(request)).status, status, `${request.url} ${status}`);
  }
  assert.deepEqual(await music.settings(), { stay_247: false, pause_when_empty: true, autoplay_mode: "off", accent: "cover", small_art: true });
});

test("signed v2 settings preserve an existing radio preference and reject invalid changes", async (t) => {
  const music = setup(t, {}, { legacyRadio: true });
  const defaults = { stay_247: false, pause_when_empty: true, autoplay_mode: "radio", accent: "cover" };
  assert.deepEqual(await music.settings(), { ...defaults, small_art: true });
  const change = (setting: object) => music.fetch(signed(JSON.stringify({ guild_id: GUILD, ...setting }), { target: SETTINGS_ROUTE }));
  assert.deepEqual(await (await change({ stay_247: true })).json(), { ...defaults, stay_247: true });
  for (const invalid of [{ stay_247: "on" }, { autoplay_mode: "yes" }, { pause_when_empty: null },
    { autoplay_mode: "off", stay_247: false }, { autoplay: false }, { stay_247: false, "": 0 }, { small_art: false }]) {
    assert.equal((await change(invalid)).status, 400);
  }
  assert.deepEqual(await (await change({ autoplay_mode: "similar" })).json(), { ...defaults, stay_247: true, autoplay_mode: "similar" });
  assert.deepEqual(await (await change({ pause_when_empty: false })).json(),
    { ...defaults, stay_247: true, autoplay_mode: "similar", pause_when_empty: false });
  assert.equal((await music.fetch(signed(JSON.stringify({ guild_id: GUILD, autoplay: true })))).status, 200);
  assert.equal((await music.settings()).autoplay_mode, "radio");
});

test("similar admission requires the flag, live epoch, mode and current revision", async (t) => {
  for (const flag of [undefined, "0", "1"]) {
    const music = setup(t, { MUSIC_POOL_SIZE: "1", MUSIC_SIMILAR_AUTOPLAY: flag });
    const { identity, epoch } = await music.lease(GUILD, "200000000000000001");
    const switchMode = (mode: string) => music.fetch(signed(JSON.stringify({ guild_id: GUILD, autoplay_mode: mode }), { target: SETTINGS_ROUTE }));
    const attempt = "ab".repeat(16);
    assert.equal((await switchMode("similar")).status, 200);
    assert.equal(music.autoplayRevision(identity, epoch, "similar"), flag === "1" ? 1 : null);
    assert.equal(music.autoplayRevision(identity, epoch), null);
    assert.equal(music.admitAutoplay(GUILD, identity, epoch + 1, 1, attempt, "similar"), null);
    assert.equal(music.admitAutoplay(GUILD, identity, epoch, 0, attempt, "similar"), null);
    assert.equal(music.admitAutoplay(GUILD, identity, epoch, 1, attempt, "similar"), flag === "1" ? NOW * 1000 + 5000 : null);
    music.settleAutoplay(identity, epoch, attempt);
    assert.equal((await switchMode("radio")).status, 200);
    assert.equal(music.admitAutoplay(GUILD, identity, epoch, 1, attempt, "similar"), null);
    assert.equal(music.admitAutoplay(GUILD, identity, epoch, 2, attempt, "similar"), null);
    assert.equal(music.admitAutoplay(GUILD, identity, epoch, 2, attempt), NOW * 1000 + 5000);
  }
});

test("signed playback controls stay on one existing channel and return only bounded song details", async (t) => {
  const channel_id = "200000000000000001", member_id = "300000000000000001";
  const available = Array.from({ length: 6 }, (_, index) => `10000000-0000-4000-8000-00000000000${index}`);
  const calls: unknown[] = [];
  const lookups: string[] = [];
  const music = setup(t, {
    MUSIC_POOL_SIZE: "1", NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_API_KEY: "ntk_fixture", TWO_MUSIC_LYRICS_ENABLED: "1",
    MUSIC_BOT: { getByName: (name: string) => ({
      command: (...args: unknown[]) => {
        calls.push([name, ...args]);
        return (args[2] as { action: string }).action === "status" ? Response.json({ current: available[0], position_ms: 0, upcoming: available, requester: member_id })
          : new Response(null, { status: 204 });
      },
    }) } as never,
  });
  t.mock.method(globalThis, "fetch", async (url: URL) => {
    if (url.pathname === `/v1/tracks/${available[0]}/lyrics`) {
      return Response.json({ trackId: available[0], source: "lrclib", instrumental: false, synced: false, lines: [], plain: "Fixture lyric" });
    }
    const mbid = url.pathname.split("/").at(-1)!;
    assert.ok(available.includes(mbid));
    lookups.push(mbid);
    return Response.json({ mbid, title: "First", artist: "Artist", duration_ms: 1000 });
  });
  const expires_at_ms = NOW * 1000 + 8_000;
  const request = (action: string, extra = {}) => signed(JSON.stringify({ guild_id: GUILD, channel_id, member_id, action,
    expires_at_ms, ...extra }), { target: SESSION_ROUTE });
  assert.deepEqual(await (await music.fetch(request("np"))).json(), { kind: "now_playing", song: null });
  assert.equal((await music.fetch(request("pause"))).status, 404);
  assert.equal((await music.fetch(request("enqueue"))).status, 400);
  assert.equal((await music.fetch(request("status"))).status, 400);
  for (const page of [0, 101]) assert.equal((await music.fetch(request("queue", { page }))).status, 400);
  assert.equal((await music.fetch(request("pause", { expires_at_ms: expires_at_ms + 2_001 }))).status, 400);
  assert.deepEqual(calls, [], "controls never allocate a lease");
  await music.lease(GUILD, channel_id);
  const pause = request("pause");
  const replay = pause.clone();
  assert.equal((await music.fetch(pause)).status, 204);
  assert.equal((await music.fetch(replay)).status, 401);
  const now = await (await music.fetch(request("np"))).json();
  assert.deepEqual(now, { kind: "now_playing", song: { mbid: available[0], title: "First", artist: "Artist" } });
  const page = await (await music.fetch(request("queue", { page: 3 }))).json();
  assert.deepEqual(page, { kind: "queue", page: 2, pages: 2, songs: [{ mbid: available[5], title: "First", artist: "Artist" }] });
  assert.deepEqual(lookups, [available[0], available[5]]);
  const lyrics = () => request("lyrics", { page: 1 });
  assert.equal((await setup(t).fetch(lyrics())).status, 404);
  assert.deepEqual(await (await music.fetch(lyrics())).json(), { kind: "lyrics", description: "Fixture lyric" });
  const invoked_at_ms = NOW * 1000 - 100;
  assert.equal((await music.fetch(request("remove_mine", { invoked_at_ms, channel_id: "200000000000000002" }))).status, 404);
  assert.equal((await music.fetch(request("remove_mine", { invoked_at_ms, requester: "300000000000000002" }))).status, 400);
  assert.equal((await music.fetch(request("remove_mine", { invoked_at_ms, expires_at_ms: NOW * 1000 }))).status, 408);
  for (const invalid of [undefined, 0, "1800000000000", expires_at_ms]) {
    assert.equal((await music.fetch(request("remove_mine", { invoked_at_ms: invalid }))).status, 400);
  }
  const edits = [
    { action: "remove", from: 1 }, { action: "move", from: 6, to: 1 }, { action: "shuffle" }, { action: "loop", mode: "queue" },
    { action: "seek", seconds: 0 }, { action: "previous" }, { action: "remove_mine", invoked_at_ms },
  ];
  for (const { action, ...fields } of edits) {
    assert.equal((await music.fetch(request(action, fields))).status, 204);
    assert.equal((await music.fetch(request(action, { ...fields, unexpected: true }))).status, 400);
  }
  assert.equal((await music.fetch(request("move", { from: 6, to: 0 }))).status, 400);
  assert.equal((await music.fetch(request("loop", { mode: "invalid" }))).status, 400);
  for (const seconds of [-1, 0.5, 1201, "10"]) {
    assert.equal((await music.fetch(request("seek", { seconds }))).status, 400);
  }
  const lease = { guild: GUILD, channel: channel_id, epoch: 1, identity: 1 };
  assert.deepEqual(calls, [{ action: "pause" }, { action: "status" }, { action: "status" }, { action: "status" }, ...edits]
    .map((command) => [`${GUILD}:1`, lease, member_id, command, expires_at_ms]));
});

test("timestamp reads the live position without issuing a player edit or allocating a lease", async (t) => {
  const channel_id = "200000000000000001", member_id = "300000000000000001";
  const current = "10000000-0000-4000-8000-000000000001";
  const commands: unknown[] = [];
  let position_ms: unknown = 354_000;
  const music = setup(t, {
    MUSIC_POOL_SIZE: "1",
    MUSIC_BOT: { getByName: () => ({ command: (_room: unknown, _member: string, command: unknown) => {
      commands.push(command);
      return Response.json({ current, upcoming: [], position_ms, duration_ms: 429_000 });
    } }) } as never,
  });
  const request = () => signed(JSON.stringify({ guild_id: GUILD, channel_id, member_id, action: "timestamp",
    expires_at_ms: NOW * 1000 + 8_000 }), { target: SESSION_ROUTE });
  assert.deepEqual(await (await music.fetch(request())).json(), { kind: "timestamp", time: null });
  assert.deepEqual(commands, []);
  await music.lease(GUILD, channel_id);
  assert.deepEqual(await (await music.fetch(request())).json(),
    { kind: "timestamp", time: { position_ms: 354_000, duration_ms: 429_000 } });
  position_ms = "354000";
  assert.equal((await music.fetch(request())).status, 503);
  assert.deepEqual(commands, [{ action: "status" }, { action: "status" }]);
});

test("the control entrypoint routes settings to the deployment guild's object only", async () => {
  const seen: string[] = [];
  const object = (name: string) => ({ fetch: async () => (seen.push(name), new Response("ok")) });
  const named = (kind: string) => ({ getByName: (name: string) => object(`${kind}:${name}`) });
  const env = { MUSIC_GUILD_ID: GUILD, GUILD_MUSIC: named("guild"), CATALOGUE: named("catalogue") };
  const control = new MusicControl({} as ExecutionContext, env as never);
  const post = (path: string) => new Request(`https://two-music.internal${path}`, { method: "POST" });
  assert.equal((await control.fetch(post(TARGET))).status, 200);
  assert.equal((await control.fetch(post(SETTINGS_ROUTE))).status, 200);
  assert.equal((await control.fetch(post(PLAY_ROUTE))).status, 200);
  assert.equal((await control.fetch(post("/internal/search"))).status, 200);
  assert.equal((await control.fetch(new Request(`https://two-music.internal${TARGET}`))).status, 404);
  assert.deepEqual(seen, [`guild:${GUILD}`, `guild:${GUILD}`, `guild:${GUILD}`, "catalogue:nntune"]);
  const dark = new MusicControl({} as ExecutionContext, { ...env, MUSIC_GUILD_ID: undefined } as never);
  assert.equal((await dark.fetch(post(TARGET))).status, 503);
});
