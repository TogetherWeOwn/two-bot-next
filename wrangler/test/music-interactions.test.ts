import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { MusicBot } from "../src/music/bot.ts";
import { ENDED, GuildMusic, type MusicEnv, NOT_LISTENING, UNAVAILABLE } from "../src/music/guild.ts";
import { control, interaction, type Press } from "../src/music/interactions.ts";

const GUILD = "100000000000000001";
const CHANNEL = "200000000000000001";
const OTHER = "200000000000000002";
const USER = "300000000000000001";
const APP = "400000000000000001";
const MESSAGE = "500000000000000001";
const ID = "twm:k3v9q2m7x4c8b1n5z6w0:41:pause";
const TOKEN = "aW50ZXJhY3Rpb246Zml4dHVyZQ.fixture-token"; // a fixture, not a credential
const hex = (bytes: ArrayBuffer) => Buffer.from(bytes).toString("hex");

test("custom_id decoding matches music-core's Control::parse fixture", () => {
  const fixture = JSON.parse(readFileSync(new URL("../../crates/music-core/tests/fixtures/controls.json", import.meta.url), "utf8"));
  for (const [id, marker, revision, action] of fixture.valid) assert.deepEqual(control(id), { marker, revision, action }, id);
  for (const id of fixture.invalid) assert.equal(control(id), undefined, id);
  assert.equal(control(42), undefined);
});

async function endpoint(t: TestContext, outcome: () => Promise<string | null> = async () => null) {
  const keys = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]) as CryptoKeyPair;
  const presses: Press[] = [];
  const pending: Promise<unknown>[] = [];
  const posts: { url: string; body: unknown }[] = [];
  t.mock.method(globalThis, "fetch", async (url: string, init: RequestInit) => {
    posts.push({ url, body: JSON.parse(String(init.body)) });
    return new Response(null, { status: 204 });
  });
  const env = {
    MUSIC_POOL_SIZE: "2", MUSIC_GUILD_ID: GUILD, MUSIC_BOT_PUBKEY_1: hex(await crypto.subtle.exportKey("raw", keys.publicKey)),
    GUILD_MUSIC: { getByName: (name: string) => ({ press: (press: Press) => (assert.equal(name, GUILD), presses.push(press), outcome()) }) },
  } as unknown as MusicEnv;
  const ctx = { waitUntil: (promise: Promise<unknown>) => pending.push(promise) };
  const send = async (payload: unknown, { path = "/interactions/1", time = Date.now(), tamper = false, settle = true } = {}) => {
    const body = typeof payload === "string" ? payload : JSON.stringify(payload);
    const timestamp = String(Math.floor(time / 1000));
    const signature = await crypto.subtle.sign("Ed25519", keys.privateKey, new TextEncoder().encode(timestamp + body));
    const request = new Request(`https://music.example${path}`, { method: "POST", body: tamper ? `${body} ` : body,
      headers: { "x-signature-ed25519": hex(signature), "x-signature-timestamp": timestamp } });
    const response = await interaction(request, env, ctx);
    if (settle) await Promise.all(pending.splice(0));
    return { status: response.status, json: response.status === 200 ? await response.json() : null };
  };
  return { send, presses, posts, pending };
}

const click = (overrides: Record<string, unknown> = {}) => ({
  type: 3, application_id: APP, token: TOKEN, guild_id: GUILD, channel_id: CHANNEL, message: { id: MESSAGE },
  member: { user: { id: USER }, roles: ["600000000000000001"], permissions: "2147483648" },
  data: { component_type: 2, custom_id: ID }, ...overrides,
});

test("only a signed, fresh request to a pooled identity's endpoint is answered", async (t) => {
  const { send, presses } = await endpoint(t);
  assert.deepEqual(await send({ type: 1 }), { status: 200, json: { type: 1 } });
  assert.equal((await send({ type: 1 }, { tamper: true })).status, 401);
  assert.equal((await send({ type: 1 }, { time: Date.now() - 6 * 60_000 })).status, 401); // a replayed body
  assert.equal((await send({ type: 1 }, { path: "/interactions/2" })).status, 401); // identity 2 has no key
  assert.equal((await send({ type: 1 }, { path: "/interactions/3" })).status, 404); // outside the pool
  assert.equal((await send({ type: 1 }, { path: "/internal/search" })).status, 404);
  assert.equal((await send("x".repeat(64 * 1024 + 1))).status, 413);
  assert.equal((await send("{not json")).status, 400);
  assert.equal((await send(click({ token: "a/b" }))).status, 400);
  assert.equal(presses.length, 0);
});

test("a press is ACKed with a deferred update first and only refusals follow up", async (t) => {
  let resolve: (value: string | null) => void = () => {};
  const { send, presses, posts, pending } = await endpoint(t, () => new Promise((done) => { resolve = done; }));
  assert.deepEqual(await send(click(), { settle: false }), { status: 200, json: { type: 6 } });
  assert.equal(presses.length, 1); // the ACK went out while the press is still unanswered
  resolve(null);
  await Promise.all(pending);
  assert.deepEqual(presses[0], { identity: 1, guild: GUILD, channel: CHANNEL, message: MESSAGE, user: USER,
    roles: ["600000000000000001"], permissions: "2147483648", customId: ID });
  assert.deepEqual(posts, []);
  const refused = await endpoint(t, async () => NOT_LISTENING);
  assert.deepEqual(await refused.send(click()), { status: 200, json: { type: 6 } });
  assert.deepEqual(refused.posts, [{ url: `https://discord.com/api/v10/webhooks/${APP}/${TOKEN}`,
    body: { content: NOT_LISTENING, flags: 64, allowed_mentions: { parse: [] } } }]);
  const failed = await endpoint(t, async () => { throw Error("DO reset"); });
  await failed.send(click());
  assert.equal((failed.posts[0]?.body as { content: string }).content, UNAVAILABLE);
});

test("a foreign or malformed press is refused at once without reaching the session", async (t) => {
  const { send, presses } = await endpoint(t);
  const refusal = { status: 200, json: { type: 4, data: { content: ENDED, flags: 64, allowed_mentions: { parse: [] } } } };
  for (const payload of [
    click({ guild_id: "100000000000000002" }),
    click({ data: { component_type: 2, custom_id: "twm:k3v9q2m7x4c8b1n5z6w0:41:Pause" } }),
    click({ data: { component_type: 3, custom_id: ID } }),
    click({ type: 2 }),
    click({ member: { user: { id: USER, bot: true }, roles: [], permissions: "0" } }),
    click({ member: { user: { id: USER }, roles: ["1 OR 1"], permissions: "0" } }),
    click({ member: { user: { id: USER }, roles: [], permissions: "-1" } }),
    click({ message: {} }),
  ]) assert.deepEqual(await send(payload), refusal);
  assert.equal(presses.length, 0);
});

const PRESS: Press = { identity: 1, guild: GUILD, channel: CHANNEL, message: MESSAGE, user: USER, roles: [], permissions: "0", customId: ID };

function guild(t: TestContext, voice: () => Response) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const forwarded: [number, Press][] = [];
  const lookups: [string, string | null][] = [];
  t.mock.method(globalThis, "fetch", async (url: string, init: RequestInit) => {
    lookups.push([url, new Headers(init.headers).get("authorization")]);
    return voice();
  });
  const storage = {
    sql: { exec: (query: string, ...args: (string | number | null)[]) => {
      const rows = db.prepare(query).all(...args);
      return { toArray: () => rows, one: () => rows[0] };
    } },
    getAlarm: async () => null, setAlarm: async () => {},
  };
  const env = { MUSIC_POOL_SIZE: "2", MUSIC_GUILD_ID: GUILD, MUSIC_BOT_TOKEN_1: "token-1",
    GUILD_MUSIC: { idFromName: (name: string) => ({ name }) },
    MUSIC_BOT: { getByName: () => ({ press: async (epoch: number, press: Press) => (forwarded.push([epoch, press]), null) }) } } as unknown as MusicEnv;
  const music = new GuildMusic({ storage, id: { equals: (other: { name: string }) => other.name === GUILD } } as unknown as DurableObjectState, env);
  return { music, forwarded, lookups };
}

test("GuildMusic forwards a press only from the live session's channel and a listener in it", async (t) => {
  const voice = { status: 200, channel: CHANNEL as string | null };
  const { music, forwarded, lookups } = guild(t, () => voice.status === 200
    ? Response.json({ channel_id: voice.channel }) : new Response("{}", { status: voice.status }));
  assert.equal(await music.press(PRESS), ENDED); // no session yet
  assert.deepEqual(await music.lease(GUILD, CHANNEL), { identity: 1, epoch: 1 });
  assert.equal(await music.press({ ...PRESS, channel: OTHER }), ENDED); // a card from another channel
  assert.equal(await music.press({ ...PRESS, identity: 2 }), ENDED);
  assert.equal(lookups.length, 0);
  assert.equal(await music.press(PRESS), null);
  assert.deepEqual(forwarded, [[1, PRESS]]);
  assert.deepEqual(lookups[0], [`https://discord.com/api/v10/guilds/${GUILD}/voice-states/${USER}`, "Bot token-1"]);
  voice.channel = OTHER;
  assert.equal(await music.press(PRESS), NOT_LISTENING);
  voice.status = 404;
  assert.equal(await music.press(PRESS), NOT_LISTENING);
  voice.status = 500;
  assert.equal(await music.press(PRESS), UNAVAILABLE);
  assert.equal(forwarded.length, 1);
  await assert.rejects(music.press({ ...PRESS, guild: "100000000000000002" }), /invalid guild/);
  await music.release(1, 1);
  assert.equal(await music.press(PRESS), ENDED);
});

function bot(answer: () => Response, phase = "running", running = true) {
  const sent: Request[] = [];
  const session = { guild: GUILD, channel: CHANNEL, identity: 1, epoch: 3, key: "ab".repeat(16), phase };
  const instance = Object.assign(Object.create(MusicBot.prototype), {
    ctx: { container: { running }, storage: { get: async () => session } },
    containerFetch: async (url: string, init: RequestInit) => (sent.push(new Request(url, init)), answer()),
  }) as MusicBot;
  return { instance, sent };
}

test("MusicBot hands a press to its own epoch's running process and bounds the refusal text", async () => {
  const applied = bot(() => new Response(null, { status: 204 }));
  assert.equal(await applied.instance.press(3, PRESS), null);
  const [request] = applied.sent;
  assert.equal(request!.url, "http://music/control");
  assert.equal(request!.headers.get("x-music-session"), "ab".repeat(16));
  assert.deepEqual(await request!.json(), PRESS);
  assert.equal(await applied.instance.press(2, PRESS), ENDED);
  assert.equal(await bot(() => new Response(null, { status: 204 }), "starting").instance.press(3, PRESS), ENDED);
  assert.equal(await bot(() => new Response(null, { status: 204 }), "running", false).instance.press(3, PRESS), ENDED);
  assert.equal(await bot(() => Response.json({ refusal: "Only a DJ can stop the player." })).instance.press(3, PRESS),
    "Only a DJ can stop the player.");
  for (const answer of [
    () => Response.json({ refusal: "line\nbreak" }), () => Response.json({ refusal: "x".repeat(201) }),
    () => Response.json({ refusal: 7 }), () => new Response("not json"), () => new Response(null, { status: 500 }),
    () => { throw Error("container gone"); },
  ]) assert.equal(await bot(answer).instance.press(3, PRESS), UNAVAILABLE);
});
