import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { GuildMusic, SETTLED_MS, type MusicEnv } from "../src/music/guild.ts";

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
const READABLE = String((1n << 10n) | (1n << 16n));
const ID = "300000000000000001";

/** A Discord stand-in: the bot user, a guild where @everyone can read history, and routed messages. */
function discord(messages: (call: Call) => Response | undefined, overwrites: unknown[] = []): Reply {
  return (call) => {
    const routed = messages(call);
    if (routed) return routed;
    if (call.path === "/users/@me") return Response.json({ id: BOT });
    if (call.path === `/guilds/${GUILD}`) return Response.json({ owner_id: OTHER_BOT, roles: [{ id: GUILD, permissions: READABLE }] });
    if (call.path === `/guilds/${GUILD}/members/${BOT}`) return Response.json({ roles: [] });
    if (call.path === `/channels/${CHANNEL}`) return Response.json({ guild_id: GUILD, permission_overwrites: overwrites });
    if (call.method === "DELETE") return new Response(null, { status: 204 });
    return new Response(null, { status: 500 });
  };
}
const sf = (offset: number) => String(((BigInt(1_800_000_000_000) - 1_420_070_400_000n) << 22n) + BigInt(offset));
const history = (call: Call) => call.method === "GET" && call.path.startsWith(`/channels/${CHANNEL}/messages?`);
const deletes = (calls: Call[]) => calls.filter((call) => call.method === "DELETE").map((call) => call.path.split("/").at(-1));

test("a card is recorded before its create, deleted by its verified ID when the lease ends, and a duplicate found by marker", async (t) => {
  const { music, calls, state, fire, cards, time } = setup(t, discord((call) => {
    if (call.method === "GET" && call.path === `/channels/${CHANNEL}/messages/${ID}`) return Response.json(card(ID, BOT, MARKER));
    if (history(call)) return Response.json([card(sf(9), BOT, MARKER)]); // a retried create's second copy
  }));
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
  await fire(); // the record finishes with a readable marker scan
  assert.deepEqual(deletes(calls), [ID, sf(9)]);
  assert.ok(calls.every((call) => call.auth === "Bot token-one"));
  assert.deepEqual(cards(), []);
  const count = calls.length;
  time.now = state.alarm!; // the pre-claimed retry wakes once and finds nothing
  await fire();
  assert.equal(calls.length, count);
  assert.equal(state.alarm, null);
});

test("a reported ID that is missing or not this card is never deleted; the card is found by marker instead", async (t) => {
  const select = { ...card(ID, BOT, MARKER), components: [{ type: 1, components: [{ type: 3, custom_id: `twm:${MARKER}:3:pause` }] }] };
  const unknown = { ...card(ID, BOT, MARKER), components: [{ type: 2, custom_id: `twm:${MARKER}:3:dance` }] };
  const overflow = { ...card(ID, BOT, MARKER), components: [{ type: 2, custom_id: `twm:${MARKER}:18446744073709551616:pause` }] };
  for (const reply of [() => Response.json(card(ID, OTHER_BOT, MARKER)), () => Response.json(select), () => Response.json(unknown), () => Response.json(overflow),
    () => new Response(null, { status: 404 })]) {
    const { calls, fire, cards, ended } = setup(t, discord((call) => {
      if (call.method === "GET" && call.path === `/channels/${CHANNEL}/messages/${ID}`) return reply();
      if (history(call)) return Response.json([card(sf(2), BOT, MARKER)]);
    }));
    await ended(ID); // a caller bug: another message's ID
    await fire();
    assert.deepEqual(cards().map((row) => row.state), ["created"]);
    await fire();
    assert.deepEqual(deletes(calls), [sf(2)]);
    assert.deepEqual(cards(), []);
  }
});

test("every copy of an unresolved card is deleted by exact marker and author, and the record waits for a pass after the create settles", async (t) => {
  const page = [
    card(sf(6), BOT, MARKER),
    card(sf(5), BOT, NEWER),
    card(sf(4), OTHER_BOT, MARKER),
    card(sf(3), BOT, MARKER, "200000000000000002"),
    { id: sf(2), channel_id: CHANNEL, author: { id: "500000000000000001" }, content: `twm:${MARKER}:3:pause` },
    card(sf(1), BOT, MARKER),
  ];
  const pages = [page, [card(sf(7), BOT, MARKER)]]; // a late create lands before the settle pass
  const { calls, fire, cards, time, state, ended } = setup(t, discord((call) => (history(call) ? Response.json(pages.shift()) : undefined)));
  const started = time.now;
  await ended(); // crashed between create and ID save
  await fire();
  const boundary = (BigInt(started - MINUTE) - 1_420_070_400_000n) << 22n;
  assert.equal(calls.filter(history).map((call) => call.path).join(), `/channels/${CHANNEL}/messages?limit=100&after=${boundary}`);
  assert.deepEqual(deletes(calls), [sf(6), sf(1)]);
  assert.deepEqual(cards().map((row) => row.state), ["unresolved"]);
  time.now = state.alarm!; // the pre-claimed retry wakes once and rearms for the settle time
  await fire();
  time.now = started + SETTLED_MS;
  await fire();
  assert.deepEqual(deletes(calls), [sf(6), sf(1), sf(7)]);
  assert.deepEqual(cards(), []);
});

test("an ambiguous create is scanned in pages and retired only after it settles and a later readable scan finds nothing", async (t) => {
  const full = Array.from({ length: 100 }, (_, index) => card(sf(index + 1), BOT, NEWER));
  const last = sf(100);
  const pages: unknown[][] = [full, [], []];
  const { calls, fire, cards, state, time, ended } = setup(t, discord((call) => (history(call) ? Response.json(pages.shift()) : undefined)));
  const started = time.now;
  await ended();
  time.now += 1000;
  await fire();
  assert.equal(state.alarm, time.now); // the next page is due at once
  assert.equal(cards()[0]!.cursor, last);
  await fire();
  assert.ok(calls.filter(history).at(-1)!.path.endsWith(`after=${last}`));
  // A first empty scan cannot prove absence: Discord may still finish the create.
  assert.deepEqual(cards().map((row) => row.state), ["unresolved"]);
  time.now = state.alarm!; // the pre-claimed retry wakes once and rearms for the settle time
  await fire();
  assert.equal(state.alarm, started + SETTLED_MS);
  time.now = started + SETTLED_MS;
  await fire();
  assert.deepEqual(cards(), []);
  assert.equal(calls.filter(history).length, 3);
  assert.deepEqual(deletes(calls), []);
});

test("a scan without permission to read history, before or after its pages, is a failure, never proof of absence", async (t) => {
  const overwrites: unknown[] = [{ id: GUILD, type: 0, allow: "0", deny: String(1n << 16n) }];
  const full = Array.from({ length: 100 }, (_, index) => card(sf(index + 1), BOT, NEWER));
  const { calls, fire, cards, state, time, ended } = setup(t, discord((call) => (history(call) ? Response.json(full) : undefined), overwrites));
  await ended(null);
  await fire();
  assert.deepEqual(calls.filter(history), []); // unreadable before the first page
  assert.deepEqual(cards().map((row) => [row.state, row.failures]), [["failed", 1]]);
  overwrites.length = 0;
  time.now = state.alarm!;
  await fire(); // page one is readable; then history is revoked and page two comes back empty
  overwrites.push({ id: GUILD, type: 0, allow: "0", deny: String(1n << 16n) });
  full.length = 0;
  time.now = state.alarm!;
  await fire();
  assert.deepEqual(cards().map((row) => [row.state, row.failures]), [["failed", 2]]);
});

test("a card in a deleted channel is retired: the channel took its messages with it", async (t) => {
  const { fire, cards, ended } = setup(t, (call) => (call.path === "/users/@me" ? Response.json({ id: BOT })
    : call.path.startsWith(`/guilds/`) ? Response.json({ owner_id: OTHER_BOT, roles: [] }) : new Response(null, { status: 404 })));
  await ended(null);
  await fire();
  assert.deepEqual(cards(), []);
});

test("a history page that does not advance or is malformed is a failure, not an endless or finished scan", async (t) => {
  for (const page of [Array.from({ length: 100 }, () => card(ID, BOT, NEWER)), [{}]]) {
    const { fire, cards, state, time, ended } = setup(t, discord((call) => (history(call) ? Response.json(page) : undefined)));
    await ended(null);
    await fire();
    assert.deepEqual(cards().map((row) => [row.failures, row.cursor]), [[1, null]]);
    assert.equal(state.alarm, time.now + 2 * MINUTE);
  }
});

test("failed cleanups back off, alert once after 24 h with a fixed reason and keep retrying daily", async (t) => {
  let status = 500;
  let hold: Promise<void> | undefined;
  const reply = discord((call) => {
    if (call.method === "GET" && call.path === `/channels/${CHANNEL}/messages/${ID}`) return Response.json(card(ID, BOT, MARKER));
    if (call.method === "DELETE") return new Response(null, { status });
    if (history(call)) return Response.json([]);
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
  await fire(); // then a readable marker scan finds no other copy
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

test("guild music settings default to autoplay off and the state accent, and persist validated staff changes", async (t) => {
  const { music, make } = setup(t, discord(() => undefined));
  assert.deepEqual(await music.settings(), { autoplay: false, accent: "state" });
  assert.deepEqual(await music.updateSettings(GUILD, { autoplay: true }), { autoplay: true, accent: "state" });
  assert.deepEqual(await music.updateSettings(GUILD, { accent: "cover" }), { autoplay: true, accent: "cover" });
  await assert.rejects(music.updateSettings(GUILD, { accent: "red" as "cover" }), /invalid accent/);
  await assert.rejects(music.updateSettings(GUILD, { autoplay: 1 as unknown as boolean }), /invalid autoplay/);
  await assert.rejects(music.updateSettings("100000000000000002", { autoplay: false }), /invalid guild/);
  assert.deepEqual(await make().settings(), { autoplay: true, accent: "cover" });
});
