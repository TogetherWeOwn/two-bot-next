import assert from "node:assert/strict";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { GuildMusic, SETTINGS_ROUTE, type MusicEnv } from "../src/music/guild.ts";
import { MusicControl } from "../src/music/index.ts";
import { PLAY_ROUTE, SESSION_ROUTE } from "../src/music/control.ts";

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

function setup(t: TestContext, overrides: Partial<MusicEnv> = {}, legacyRadio = false) {
  const db = new DatabaseSync(":memory:");
  if (legacyRadio) db.exec("CREATE TABLE settings (id INTEGER PRIMARY KEY, autoplay INTEGER NOT NULL, accent TEXT NOT NULL); INSERT INTO settings VALUES (1, 1, 'cover')");
  t.after(() => db.close());
  t.mock.method(Date, "now", () => NOW * 1000);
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
  const music = setup(t, {
    MUSIC_POOL_SIZE: "1", NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com",
    NNTUNE_API_KEY: "ntk_fixture", MUSIC_BOT: { getByName: (name: string) => ({
      enqueue: (...args: unknown[]) => (calls.push([name, ...args]), 204),
    }) } as never,
  });
  t.mock.method(globalThis, "fetch", async (url: URL) => {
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
  assert.deepEqual(calls, [false, true].map((next) => [`${GUILD}:1`, {
    guild: GUILD, channel: channel_id, identity: 1, epoch: 1 }, member_id, recording_mbid, 1000, expires_at_ms, next, undefined]));
});

test("a signed staff change is applied once; unsigned, stale and malformed ones never write", async (t) => {
  const music = setup(t);
  const body = JSON.stringify({ guild_id: GUILD, autoplay: true });
  const once = signed(body);
  const replay = once.clone();
  assert.deepEqual(await (await music.fetch(once)).json(), { autoplay: true, accent: "state" });
  assert.equal((await music.fetch(replay)).status, 401, "a nonce is claimed once");
  const cover = await music.fetch(signed(JSON.stringify({ guild_id: GUILD, accent: "cover" })));
  assert.deepEqual(await cover.json(), { autoplay: true, accent: "cover" });
  await music.updateSettings(GUILD, { autoplay_mode: "off", accent: "state" });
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
  assert.deepEqual(await music.settings(), { stay_247: false, pause_when_empty: true, autoplay_mode: "off", accent: "state" });
});

test("signed v2 settings preserve an existing radio preference and reject invalid changes", async (t) => {
  const music = setup(t, {}, true);
  const defaults = { stay_247: false, pause_when_empty: true, autoplay_mode: "radio", accent: "cover" };
  assert.deepEqual(await music.settings(), defaults);
  const change = (setting: object) => music.fetch(signed(JSON.stringify({ guild_id: GUILD, ...setting }), { target: SETTINGS_ROUTE }));
  assert.deepEqual(await (await change({ stay_247: true })).json(), { ...defaults, stay_247: true });
  for (const invalid of [{ stay_247: "on" }, { autoplay_mode: "yes" }, { pause_when_empty: null },
    { autoplay_mode: "off", stay_247: false }, { autoplay: false }, { stay_247: false, "": 0 }]) {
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
      return Response.json({ track_id: available[0], synced: null, plain: "Fixture lyric", instrumental: false, source: "LRCLIB", fetched_at: "2026-12-04T23:30:00Z" });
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
