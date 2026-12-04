import assert from "node:assert/strict";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { GuildMusic, type MusicEnv } from "../src/music/guild.ts";
import { MusicControl } from "../src/music/index.ts";
import { PLAY_ROUTE } from "../src/music/control.ts";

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

function setup(t: TestContext, overrides: Partial<MusicEnv> = {}) {
  const db = new DatabaseSync(":memory:");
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
  assert.deepEqual(calls, [[`${GUILD}:1`, { guild: GUILD, channel: channel_id, identity: 1, epoch: 1 }, member_id,
    recording_mbid, 1000, expires_at_ms]]);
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
  await music.updateSettings(GUILD, { autoplay: false, accent: "state" });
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
  assert.deepEqual(await music.settings(), { autoplay: false, accent: "state" });
});

test("the control entrypoint routes settings to the deployment guild's object only", async () => {
  const seen: string[] = [];
  const object = (name: string) => ({ fetch: async () => (seen.push(name), new Response("ok")) });
  const named = (kind: string) => ({ getByName: (name: string) => object(`${kind}:${name}`) });
  const env = { MUSIC_GUILD_ID: GUILD, GUILD_MUSIC: named("guild"), CATALOGUE: named("catalogue") };
  const control = new MusicControl({} as ExecutionContext, env as never);
  const post = (path: string) => new Request(`https://two-music.internal${path}`, { method: "POST" });
  assert.equal((await control.fetch(post(TARGET))).status, 200);
  assert.equal((await control.fetch(post(PLAY_ROUTE))).status, 200);
  assert.equal((await control.fetch(post("/internal/search"))).status, 200);
  assert.equal((await control.fetch(new Request(`https://two-music.internal${TARGET}`))).status, 404);
  assert.deepEqual(seen, [`guild:${GUILD}`, `guild:${GUILD}`, "catalogue:nntune"]);
  const dark = new MusicControl({} as ExecutionContext, { ...env, MUSIC_GUILD_ID: undefined } as never);
  assert.equal((await dark.fetch(post(TARGET))).status, 503);
});
