import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { MusicBot } from "../src/music/bot.ts";
import { ENDED, GuildMusic, LEASE_MS, type MusicEnv, NOT_LISTENING, UNAVAILABLE } from "../src/music/guild.ts";
import { control, followUp, interaction, type Press } from "../src/music/interactions.ts";
import worker from "../src/music/index.ts";
import { REQUEST_ID_HEADER } from "../src/request-id.ts";

const [GUILD, CHANNEL, OTHER, USER, APP, MESSAGE, ROLE, PRESS_ID] = ["100000000000000001", "200000000000000001", "200000000000000002",
  "300000000000000001", "400000000000000001", "500000000000000001", "600000000000000001", "700000000000000001"];
const ID = "twm:k3v9q2m7x4c8b1n5z6w0:41:pause";
const REQUEST_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const TOKEN = "aW50ZXJhY3Rpb246Zml4dHVyZQ.fixture-token"; // a fixture, not a credential
const LIVE = Date.now() + 60 * 60_000; // a lease or signature still well within its window
const PRESS: Press = { id: PRESS_ID, until: LIVE, identity: 1, guild: GUILD, channel: CHANNEL, message: MESSAGE, user: USER, roles: [ROLE], permissions: "8", customId: ID };
const hex = (bytes: ArrayBuffer) => Buffer.from(bytes).toString("hex");
const status = (code: number) => () => new Response(null, { status: code });

test("custom_id decoding matches music-core's Control::parse fixture", () => {
  const fixture = JSON.parse(readFileSync(new URL("../../crates/music-core/tests/fixtures/controls.json", import.meta.url), "utf8"));
  for (const [id, marker, revision, action] of fixture.valid) assert.deepEqual(control(id), { marker, revision, action }, id);
  for (const id of [...fixture.invalid, 42]) assert.equal(control(id), undefined, id);
});

async function endpoint(t: TestContext, outcome: () => Promise<string | null> = async () => null) {
  const keys = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]) as CryptoKeyPair;
  const [presses, pending, posts] = [[] as Press[], [] as Promise<unknown>[], [] as { url: string; body: unknown }[]];
  t.mock.method(globalThis, "fetch", async (url: string, init: RequestInit) => (posts.push({ url, body: JSON.parse(String(init.body)) }), status(204)()));
  const env = {
    MUSIC_POOL_SIZE: "2", MUSIC_GUILD_ID: GUILD, MUSIC_BOT_APP_1: APP, MUSIC_BOT_PUBKEY_1: hex(await crypto.subtle.exportKey("raw", keys.publicKey)),
    GUILD_MUSIC: { getByName: (name: string) => ({ press: (press: Press) => (assert.equal(name, GUILD), presses.push(press), outcome()) }) },
  } as unknown as MusicEnv;
  const send = async (payload: unknown, { path = "/interactions/1", time = Date.now(), tamper = false, settle = true } = {}) => {
    const body = typeof payload === "string" ? payload : JSON.stringify(payload);
    const timestamp = String(Math.floor(time / 1000));
    const signature = await crypto.subtle.sign("Ed25519", keys.privateKey, new TextEncoder().encode(timestamp + body));
    const response = await worker.fetch(new Request(`https://music.example${path}`, { method: "POST", body: tamper ? `${body} ` : body,
      headers: { "x-signature-ed25519": hex(signature), "x-signature-timestamp": timestamp, [REQUEST_ID_HEADER]: REQUEST_ID } }),
      env, { waitUntil: (p) => pending.push(p) } as ExecutionContext);
    if (settle) await Promise.all(pending.splice(0));
    assert.equal(response.headers.get(REQUEST_ID_HEADER), REQUEST_ID);
    return { status: response.status, json: response.status === 200 ? await response.json() : null };
  };
  return { send, presses, posts, pending, env };
}

const click = (overrides: Record<string, unknown> = {}) => ({
  id: PRESS_ID, type: 3, application_id: APP, token: TOKEN, guild_id: GUILD, channel: { id: CHANNEL }, message: { id: MESSAGE },
  member: { user: { id: USER }, roles: [ROLE], permissions: "8" }, data: { component_type: 2, custom_id: ID }, ...overrides,
});

const PING = { type: 1, application_id: APP };

test("only a signed, fresh, prompt request to a pooled identity's endpoint is answered", async (t) => {
  const { send, presses, env } = await endpoint(t);
  assert.deepEqual(await send(PING), { status: 200, json: { type: 1 } });
  assert.equal((await send({ ...PING, application_id: OTHER })).status, 401); // another app's key in this route's config
  assert.equal((await send(PING, { tamper: true })).status, 401);
  assert.equal((await send(PING, { time: Date.now() - 6 * 60_000 })).status, 401); // a replayed body
  assert.equal((await send(PING, { path: "/interactions/2" })).status, 401); // identity 2 has no key
  assert.equal((await send(PING, { path: "/interactions/3" })).status, 404); // outside the pool
  assert.equal((await send(PING, { path: "/internal/search" })).status, 404);
  assert.equal((await send("x".repeat(64 * 1024 + 1))).status, 413);
  assert.equal((await send("{not json")).status, 400);
  assert.equal((await send(click({ token: "a/b" }))).status, 400);
  // Unsigned, a body is never read; signed, one still streaming near the 3 s ACK deadline is refused.
  const stalled = (headers: Record<string, string>) => interaction(new Request("https://music.example/interactions/1", { method: "POST", duplex: "half",
    headers, body: new ReadableStream({ start: (controller) => controller.enqueue(new TextEncoder().encode("{")) }) } as RequestInit), env, { waitUntil: () => {} });
  assert.equal((await stalled({})).status, 401);
  const signature = { "x-signature-ed25519": "00".repeat(64), "x-signature-timestamp": String(Math.floor(Date.now() / 1000)) };
  const alive = setInterval(() => {}, 1_000); // AbortSignal.timeout alone does not keep Node's event loop running
  assert.equal((await stalled(signature)).status, 413);
  clearInterval(alive);
  assert.equal(presses.length, 0);
});

test("a follow-up Discord rejects before it has seen the ACK is retried", async (t) => {
  const answers: number[] = [];
  const calls = t.mock.method(globalThis, "fetch", async () => status(answers.shift() ?? 404)());
  // Retried until accepted, given up after the last delay, and final on any other answer.
  for (const [replies, total] of [[[404, 404, 204], 3], [[404, 404, 404, 404], 6], [[400], 7]] as const) {
    answers.splice(0, Infinity, ...replies);
    await followUp(APP, TOKEN, ENDED, [1, 1]);
    assert.equal(calls.mock.callCount(), total);
  }
});

test("a press is ACKed with a deferred update first and only refusals follow up", async (t) => {
  const log = t.mock.method(console, "warn", () => {});
  let resolve: (value: string | null) => void = () => {};
  const { send, presses, posts, pending } = await endpoint(t, () => new Promise((done) => { resolve = done; }));
  assert.deepEqual(await send(click(), { settle: false }), { status: 200, json: { type: 6 } });
  assert.deepEqual(presses, [{ ...PRESS, until: presses[0]!.until }]); // the ACK went out while the press is still unanswered
  assert.ok(Math.abs(presses[0]!.until - (Date.now() + 5 * 60_000)) < 2_000); // the signature's own acceptance deadline
  resolve(null);
  await Promise.all(pending);
  assert.deepEqual(posts, []);
  assert.equal((await send(click({ id: "700000000000000009", channel: undefined, channel_id: CHANNEL }), { settle: false })).json.type, 6); // the legacy channel field
  const refused = await endpoint(t, async () => NOT_LISTENING);
  assert.deepEqual(await refused.send(click()), { status: 200, json: { type: 6 } });
  assert.deepEqual(refused.posts, [{ url: `https://discord.com/api/v10/webhooks/${APP}/${TOKEN}`,
    body: { content: `${NOT_LISTENING}\n-# Ref: ${REQUEST_ID}`, flags: 64, allowed_mentions: { parse: [] } } }]);
  const failed = await endpoint(t, async () => { throw Error("DO reset"); });
  await failed.send(click());
  assert.equal((failed.posts[0]?.body as { content: string }).content, `${UNAVAILABLE}\n-# Ref: ${REQUEST_ID}`);
  const logged = [JSON.stringify({ event: "music_interaction_refused", request_id: REQUEST_ID })];
  assert.deepEqual(log.mock.calls.map((call) => call.arguments), [logged, logged]);
});

test("a foreign or malformed press is refused at once without reaching the session", async (t) => {
  const { send, presses } = await endpoint(t);
  const refusal = { status: 200, json: { type: 4, data: { content: `${ENDED}\n-# Ref: ${REQUEST_ID}`, flags: 64, allowed_mentions: { parse: [] } } } };
  const member = (user: object, roles: string[], permissions: string) => ({ member: { user: { id: USER, ...user }, roles, permissions } });
  for (const payload of [{ guild_id: "100000000000000002" }, { data: { component_type: 2, custom_id: ID.replace("pause", "Pause") } },
    { data: { component_type: 3, custom_id: ID } }, { type: 2 }, member({ bot: true }, [], "0"), member({}, ["1 OR 1"], "0"),
    member({}, [], "-1"), { message: {} }]) assert.deepEqual(await send(click(payload)), refusal);
  assert.equal(presses.length, 0);
});

function guild(t: TestContext, voice: () => Response) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const [forwarded, lookups] = [[] as [number, Press][], [] as [string, string | null][]];
  t.mock.method(globalThis, "fetch", async (url: string, init: RequestInit) => (lookups.push([url, new Headers(init.headers).get("authorization")]), voice()));
  const exec = (query: string, ...args: (string | number | null)[]) => {
    const rows = db.prepare(query).all(...args);
    return { toArray: () => rows, one: () => rows[0] };
  };
  const env = { MUSIC_POOL_SIZE: "2", MUSIC_GUILD_ID: GUILD, MUSIC_BOT_TOKEN_1: "token-1", GUILD_MUSIC: { idFromName: (name: string) => ({ name }) },
    MUSIC_BOT: { getByName: () => ({ press: async (epoch: number, press: Press) => (forwarded.push([epoch, press]), null) }) } } as unknown as MusicEnv;
  const state = { storage: { sql: { exec }, getAlarm: async () => null, setAlarm: async () => {} }, id: { equals: (other: { name: string }) => other.name === GUILD } };
  return { music: new GuildMusic(state as unknown as DurableObjectState, env), forwarded, lookups };
}

test("GuildMusic forwards a press only from the live session's channel and a listener in it", async (t) => {
  let next = 1n; // each press is a new interaction
  const fresh = (change: Partial<Press> = {}) => ({ ...PRESS, id: String(BigInt(PRESS_ID) + next++), ...change });
  const voice = { status: 200, channel: CHANNEL, during: () => {} };
  const { music, forwarded, lookups } = guild(t, () => (voice.during(), voice.status === 200)
    ? Response.json({ channel_id: voice.channel }) : status(voice.status)());
  assert.equal(await music.press(fresh()), ENDED); // no session yet
  assert.deepEqual(await music.lease(GUILD, CHANNEL), { identity: 1, epoch: 1 });
  assert.equal(await music.press(fresh({ channel: OTHER })), ENDED); // a card from another channel
  assert.equal(await music.press(fresh({ identity: 2 })), ENDED);
  assert.equal(lookups.length, 0);
  const first = fresh();
  assert.equal(await music.press(first), null);
  assert.deepEqual(forwarded, [[1, first]]);
  assert.equal(await music.press(first), null); // a replay of the same signed press does nothing
  assert.equal(await music.press(fresh({ until: Date.now() })), null); // past its signature window
  assert.deepEqual([forwarded.length, lookups.length], [1, 1]);
  assert.deepEqual(lookups[0], [`https://discord.com/api/v10/guilds/${GUILD}/voice-states/${USER}`, "Bot token-1"]);
  for (const [code, channel, refusal] of [[200, OTHER, NOT_LISTENING], [404, CHANNEL, NOT_LISTENING], [500, CHANNEL, UNAVAILABLE]] as const) {
    Object.assign(voice, { status: code, channel });
    assert.equal(await music.press(fresh()), refusal);
  }
  await assert.rejects(music.press(fresh({ guild: "100000000000000002" })), /invalid guild/);
  // The lease lapses while Discord answers the voice lookup: the old process is never reached.
  const time = { now: Date.now() };
  t.mock.method(Date, "now", () => time.now);
  Object.assign(voice, { status: 200, during: () => { time.now += LEASE_MS; } });
  assert.equal(await music.press(fresh()), ENDED);
  assert.equal(forwarded.length, 1);
  Object.assign(voice, { during: () => {} });
  time.now -= LEASE_MS;
  await music.release(1, 1);
  assert.equal(await music.press(fresh()), ENDED);
});

function bot(answer: () => Response, phase = "running", running = true, stopped = 0) {
  const sent: Request[] = [];
  const session = { guild: GUILD, channel: CHANNEL, identity: 1, epoch: 3, key: "ab".repeat(16), phase };
  const port = { fetch: async (url: string, init: RequestInit) => (sent.push(new Request(url, init)), answer()) };
  const container = { running, getTcpPort: (number: number) => (assert.equal(number, 8080), port) };
  const instance = Object.assign(Object.create(MusicBot.prototype), { stopped, defaultPort: 8080, ctx: { container, storage: { get: async () => session } },
    containerFetch: () => assert.fail("containerFetch would start a stopped container") }) as MusicBot;
  return { instance, sent };
}

test("MusicBot hands a press to its own epoch's running process and bounds the refusal text", async () => {
  const applied = bot(status(204));
  assert.equal(await applied.instance.press(3, PRESS, LIVE), null);
  const [request] = applied.sent;
  assert.deepEqual([request!.url, request!.headers.get("x-music-session")], ["http://music/control", "ab".repeat(16)]);
  assert.deepEqual(await request!.json(), PRESS);
  assert.equal(await applied.instance.press(2, PRESS, LIVE), ENDED);
  // Starting, exited, or a stop of this epoch under way: nothing is sent.
  for (const ended of [bot(status(204), "starting"), bot(status(204), "running", false), bot(status(204), "running", true, 3)]) {
    assert.equal(await ended.instance.press(3, PRESS, LIVE), ENDED);
    assert.equal(ended.sent.length, 0);
  }
  assert.equal(await bot(status(204)).instance.press(3, PRESS, Date.now()), ENDED); // the lease lapsed during the hand-off
  assert.equal(await bot(() => Response.json({ refusal: "dj" })).instance.press(3, PRESS, LIVE), "Only a DJ can do that.");
  // Only a known code from a small body maps to text; the container's own words never reach the clicker.
  for (const answer of [() => Response.json({ refusal: "[Log in](https://evil.example)" }), () => Response.json({ refusal: "constructor" }),
    () => Response.json({ refusal: "dj", pad: "x".repeat(256) }), () => new Response("not json"), status(500), () => { throw Error("container gone"); },
  ]) assert.equal(await bot(answer).instance.press(3, PRESS, LIVE), UNAVAILABLE);
});
