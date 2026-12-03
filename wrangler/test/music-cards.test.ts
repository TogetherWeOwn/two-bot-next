import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { GuildMusic, type MusicEnv } from "../src/music/guild.ts";

const GUILD = "100000000000000001";
const CHANNEL = "200000000000000001";
const BOT = "400000000000000001";
const OTHER_BOT = "400000000000000002";
const MARKER = "abcdefghij0123456789";
const NEWER = "zyxwvutsrq9876543210";
const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

type Call = { method: string; path: string; auth: string | null };
type Reply = (call: Call) => Response | Promise<Response>;

function setup(t: TestContext, reply: Reply, db = new DatabaseSync(":memory:")) {
  t.after(() => db.isOpen && db.close());
  const time = { now: 1_800_000_000_000 };
  t.mock.method(Date, "now", () => time.now);
  const calls: Call[] = [];
  t.mock.method(globalThis, "fetch", async (input: string, init: RequestInit) => {
    const url = new URL(input);
    assert.equal(url.origin, "https://discord.com");
    const call = { method: init.method ?? "GET", path: url.pathname.replace("/api/v10", "") + url.search,
      auth: new Headers(init.headers).get("authorization") };
    calls.push(call);
    return reply(call);
  });
  const state = { alarm: null as number | null };
  const storage = {
    sql: { exec: (query: string, ...args: (string | number | null)[]) => {
      const rows = db.prepare(query).all(...args);
      return { toArray: () => rows, one: () => rows[0] };
    } },
    getAlarm: async () => state.alarm,
    setAlarm: async (at: number) => { state.alarm = at; },
  };
  const env = {
    MUSIC_POOL_SIZE: "2", MUSIC_GUILD_ID: GUILD, MUSIC_BOT_TOKEN_1: "token-one",
    GUILD_MUSIC: { idFromName: (name: string) => ({ name }) },
    MUSIC_BOT: { getByName: () => ({ stopAndConfirm: async () => true }) },
  } as unknown as MusicEnv;
  const id = { equals: (other: { name: string }) => other.name === GUILD };
  const make = () => new GuildMusic({ storage, id } as unknown as DurableObjectState, env);
  const music = make();
  // The runtime clears a fired alarm before calling alarm().
  const fire = () => { state.alarm = null; return music.alarm(); };
  const cards = () => db.prepare("SELECT marker, state, failures, alerted, due, cursor FROM cards").all();
  /** A session that begins MARKER, optionally settles it, and ends. */
  const ended = async (message?: string | null) => {
    await music.lease(GUILD, CHANNEL);
    await music.cardBegin(1, 1, MARKER);
    if (message !== undefined) await music.cardSettled(1, 1, MARKER, message);
    await music.release(1, 1);
  };
  return { music, make, time, calls, state, fire, cards, ended };
}

const card = (id: string, author: string, marker: string, channel = CHANNEL) => ({
  id, channel_id: channel, author: { id: author },
  components: [{ type: 17, components: [{ type: 9, accessory: { type: 2, custom_id: `twm:${marker}:3:pause` } }] }],
});
const ID = "300000000000000001";

/** A Discord stand-in: the bot user and routed messages. */
function discord(messages: (call: Call) => Response | undefined): Reply {
  return (call) => {
    const routed = messages(call);
    if (routed) return routed;
    if (call.path === "/users/@me") return Response.json({ id: BOT });
    if (call.method === "DELETE") return new Response(null, { status: 204 });
    return new Response(null, { status: 500 });
  };
}
const deletes = (calls: Call[]) => calls.filter((call) => call.method === "DELETE").map((call) => call.path.split("/").at(-1));

test("a card is recorded before its create and deleted by its verified ID when the lease ends", async (t) => {
  const { music, calls, state, fire, cards, time } = setup(t, discord((call) =>
    call.method === "GET" && call.path === `/channels/${CHANNEL}/messages/${ID}` ? Response.json(card(ID, BOT, MARKER)) : undefined));
  assert.deepEqual(await music.lease(GUILD, CHANNEL), { identity: 1, epoch: 1 });
  await assert.rejects(music.cardBegin(1, 1, "ABCDEFGHIJ0123456789"), /invalid marker/);
  await assert.rejects(music.cardBegin(1, 1, "twm:abcdefghij012345"), /invalid marker/);
  assert.equal(await music.cardBegin(1, 2, MARKER), false); // a stale epoch never creates a card
  assert.equal(await music.cardBegin(1, 1, MARKER), true);
  assert.equal(await music.cardBegin(1, 1, MARKER), true); // a retried begin is idempotent
  assert.equal(await music.cardBegin(2, 1, MARKER), false); // no slot: identity 2 holds no lease
  await assert.rejects(music.cardSettled(1, 1, MARKER, "1 OR 1=1"), /invalid message/);
  await music.cardSettled(1, 1, MARKER, ID);
  await music.cardSettled(1, 1, MARKER, "300000000000000009"); // only the first outcome counts
  time.now += 1000;
  await music.release(1, 1);
  assert.equal(state.alarm, time.now);
  assert.equal(await music.cardBegin(1, 1, NEWER), false); // the ended lease cannot add cards
  await fire();
  assert.deepEqual(calls.map((call) => `${call.method} ${call.path}`), [
    "GET /users/@me", `GET /channels/${CHANNEL}/messages/${ID}`, `DELETE /channels/${CHANNEL}/messages/${ID}`,
  ]);
  assert.ok(calls.every((call) => call.auth === "Bot token-one"));
  assert.deepEqual(cards(), []);
  time.now = state.alarm!; // the pre-claimed retry wakes once and finds nothing
  await fire();
  assert.equal(calls.length, 3);
  assert.equal(state.alarm, null);
});

test("a reported ID that is missing or not this card is never deleted, and its record is kept", async (t) => {
  const select = { ...card(ID, BOT, MARKER), components: [{ type: 1, components: [{ type: 3, custom_id: `twm:${MARKER}:3:pause` }] }] };
  const unknown = { ...card(ID, BOT, MARKER), components: [{ type: 2, custom_id: `twm:${MARKER}:3:dance` }] };
  const overflow = { ...card(ID, BOT, MARKER), components: [{ type: 2, custom_id: `twm:${MARKER}:18446744073709551616:pause` }] };
  for (const reply of [() => Response.json(card(ID, OTHER_BOT, MARKER)), () => Response.json(select), () => Response.json(unknown), () => Response.json(overflow),
    () => new Response(null, { status: 404 })]) {
    const { calls, fire, cards, ended } = setup(t, discord((call) =>
      call.method === "GET" && call.path === `/channels/${CHANNEL}/messages/${ID}` ? reply() : undefined));
    await ended(ID); // a caller bug: another message's ID
    await fire();
    await fire();
    assert.deepEqual(deletes(calls), []);
    assert.deepEqual(cards().map((row) => [row.state, row.failures]), [["created", 1]]); // kept for the marker scan
  }
});

test("failed cleanups back off, alert once after 24 h with a fixed reason and keep retrying daily", async (t) => {
  let status = 500;
  let hold: Promise<void> | undefined;
  const reply = discord((call) => {
    if (call.method === "GET" && call.path === `/channels/${CHANNEL}/messages/${ID}`) return Response.json(card(ID, BOT, MARKER));
    if (call.method === "DELETE") return new Response(null, { status });
  });
  const { fire, cards, state, time, ended } = setup(t, async (call) => {
    await hold;
    return reply(call);
  });
  const errors: string[] = [];
  // Only the cleanup event: Node may also report its SQLite warning through console.error.
  t.mock.method(console, "error", (line: unknown) => String(line).includes("music_card_cleanup_exhausted") && errors.push(String(line)));
  await ended(ID);
  const endedAt = time.now;
  // The retry is claimed and armed before the network wait, so a reset still retries.
  let release!: () => void;
  hold = new Promise((resolve) => { release = resolve; });
  const pending = fire();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(state.alarm, time.now + 2 * MINUTE);
  release();
  await pending;
  hold = undefined;
  const delays = [2 * MINUTE];
  for (let attempt = 0; attempt < 8; attempt++) {
    time.now = state.alarm!;
    await fire();
    delays.push(state.alarm! - time.now);
  }
  assert.deepEqual(delays.map((delay) => delay / MINUTE), [2, 4, 8, 16, 32, 64, 128, 240, 240]);
  assert.deepEqual(errors, []);
  time.now = endedAt + DAY;
  await fire();
  assert.equal(state.alarm, time.now + DAY);
  time.now += DAY;
  await fire();
  assert.equal(errors.length, 1);
  assert.deepEqual(JSON.parse(errors[0]!), { event: "music_card_cleanup_exhausted", failures: 10, state: "created", reason: "delete_500" });
  assert.deepEqual(cards().map((row) => [row.failures, row.alerted]), [[11, 1]]);
  status = 404; // deleted by someone else meanwhile
  time.now += DAY;
  await fire();
  assert.deepEqual(cards(), []);
});

test("an identity without a token keeps its card record and retries", async (t) => {
  const { music, fire, cards, calls } = setup(t, discord(() => undefined));
  await music.lease(GUILD, CHANNEL);
  await music.lease(GUILD, "200000000000000002"); // identity 2 has no token
  await music.cardBegin(2, 1, MARKER);
  await music.cardSettled(2, 1, MARKER, ID);
  await music.release(2, 1);
  await fire();
  assert.deepEqual(calls, []);
  assert.deepEqual(cards().map((row) => row.failures), [1]);
});

test("card records are capped per lease", async (t) => {
  const { music } = setup(t, discord(() => undefined));
  await music.lease(GUILD, CHANNEL);
  for (const index of [0, 1, 2, 3]) assert.equal(await music.cardBegin(1, 1, `abcdefghij012345678${index}`), true);
  assert.equal(await music.cardBegin(1, 1, "abcdefghij0123456784"), false);
  assert.equal(await music.cardBegin(1, 1, "abcdefghij0123456783"), true); // a retried begin still succeeds
});
