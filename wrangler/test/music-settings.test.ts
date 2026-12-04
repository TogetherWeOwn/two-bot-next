import assert from "node:assert/strict";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { GuildMusic, type MusicEnv } from "../src/music/guild.ts";
import { MusicControl } from "../src/music/index.ts";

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

function setup(t: TestContext) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  t.mock.method(Date, "now", () => NOW * 1000);
  const storage = {
    sql: { exec: (query: string, ...args: (string | number | null)[]) => {
      const rows = db.prepare(query).all(...args);
      return { toArray: () => rows, one: () => rows[0] };
    } },
    transactionSync: <T>(run: () => T) => run(),
  };
  const env = {
    MUSIC_GUILD_ID: GUILD, MUSIC_CONTROL_HMAC: KEY.toString("hex"),
    GUILD_MUSIC: { idFromName: (name: string) => ({ name }) },
  } as unknown as MusicEnv;
  const id = { equals: (other: { name: string }) => other.name === GUILD };
  return new GuildMusic({ storage, id } as unknown as DurableObjectState, env);
}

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
    [signed(body, { target: `${TARGET}?x=1` }), 404],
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
  const env = {
    MUSIC_GUILD_ID: GUILD,
    GUILD_MUSIC: { getByName: (name: string) => object(`guild:${name}`) },
    CATALOGUE: { getByName: (name: string) => object(`catalogue:${name}`) },
  };
  const control = new MusicControl({} as ExecutionContext, env as never);
  const post = (path: string) => new Request(`https://two-music.internal${path}`, { method: "POST" });
  assert.equal((await control.fetch(post(TARGET))).status, 200);
  assert.equal((await control.fetch(post("/internal/search"))).status, 200);
  assert.equal((await control.fetch(new Request(`https://two-music.internal${TARGET}`))).status, 404);
  assert.deepEqual(seen, [`guild:${GUILD}`, "catalogue:nntune"]);
  const dark = new MusicControl({} as ExecutionContext, { ...env, MUSIC_GUILD_ID: undefined } as never);
  assert.equal((await dark.fetch(post(TARGET))).status, 503);
});
