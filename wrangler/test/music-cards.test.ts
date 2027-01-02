import assert from "node:assert/strict";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { cardUpdate, emojiInventory } from "../src/music/card.ts";
import { SESSION_ROUTE } from "../src/music/control.ts";
import emojis from "../src/music/emojis.json" with { type: "json" };
import { ENDED, ENDED_CARD_MS, GuildMusic, NOT_IN_VOICE, notPermitted, SETTLED_MS, STAFF_ONLY, UNAVAILABLE, type MusicEnv } from "../src/music/guild.ts";
import { deny, discordAnswer } from "./fixtures/music-discord.ts";

const GUILD = "100000000000000001";
const CHANNEL = "200000000000000001";
const BOT = "400000000000000001";
const OTHER_BOT = "400000000000000002";
const MARKER = "abcdefghij0123456789";
const NEWER = "zyxwvutsrq9876543210";
const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

type Call = { method: string; path: string; auth: string | null; body?: Record<string, unknown> };
type Reply = (call: Call) => Response | Promise<Response>;

function setup(t: TestContext, reply: Reply, db = new DatabaseSync(":memory:"), extra: Record<string, unknown> = {}) {
  t.after(() => db.isOpen && db.close());
  const time = { now: 1_800_000_000_000 };
  t.mock.method(Date, "now", () => time.now);
  const calls: Call[] = [];
  t.mock.method(globalThis, "fetch", async (input: string, init: RequestInit) => {
    const url = new URL(input);
    assert.equal(url.origin, "https://discord.com");
    const call = { method: init.method ?? "GET", path: url.pathname.replace("/api/v10", "") + url.search,
      auth: new Headers(init.headers).get("authorization"), body: typeof init.body === "string" ? JSON.parse(init.body) : undefined };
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
    deleteAlarm: async () => { state.alarm = null; },
  };
  const env = {
    MUSIC_POOL_SIZE: "2", MUSIC_GUILD_ID: GUILD, MUSIC_BOT_TOKEN_1: "token-one", MUSIC_BOT_APP_1: BOT,
    GUILD_MUSIC: { idFromName: (name: string) => ({ name }) },
    MUSIC_BOT: { getByName: () => ({ stopAndConfirm: async () => true }) },
    ...extra,
  } as unknown as MusicEnv;
  const id = { equals: (other: { name: string }) => other.name === GUILD };
  const make = () => new GuildMusic({ storage, id } as unknown as DurableObjectState, env);
  const music = make();
  // The runtime clears a fired alarm before calling alarm().
  const fire = () => { state.alarm = null; return music.alarm(); };
  const cards = () => db.prepare("SELECT marker, state, failures, alerted, due, cursor FROM cards").all();
  const ended = async (message?: string | null) => {
    await music.lease(GUILD, CHANNEL);
    await music.cardBegin(1, 1, MARKER);
    if (message !== undefined) await music.cardSettled(1, 1, MARKER, message);
    await music.release(1, 1);
  };
  const drain = async (limit = 8) => {
    for (let wake = 0; wake < limit && cards().length; wake++) {
      time.now = Math.max(time.now, state.alarm ?? time.now);
      await fire();
    }
  };
  return { music, make, time, calls, state, fire, cards, ended, drain };
}

const card = (id: string, author: string, marker: string, channel = CHANNEL) => ({
  id, channel_id: channel, author: { id: author },
  components: [{ type: 17, components: [{ type: 9, accessory: { type: 2, custom_id: `twm:${marker}:3:pause` } }] }],
});
const READABLE = String((1n << 10n) | (1n << 16n));
const ID = "300000000000000001";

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
const missing = (code: number) => Response.json({ code, message: "Unknown" }, { status: 404 });
const history = (call: Call) => call.method === "GET" && call.path.startsWith(`/channels/${CHANNEL}/messages?`);
const deletes = (calls: Call[]) => calls.filter((call) => call.method === "DELETE").map((call) => call.path.split("/").at(-1));

test("the next card edit clears erased requester and radio tags without pinging", async (t) => {
  let allowed: string[] | null = [ID, OTHER_BOT];
  const { music, calls, time } = setup(t, ({ method }) => method === "POST"
    ? Response.json(card(ID, BOT, MARKER)) : new Response(null, { status: 204 }), undefined, {
    MUSIC_CONTROL_HMAC: "01".repeat(32),
    TWO_BOT: { fetch: async (req: Request) => {
      assert.equal(new URL(req.url).pathname, "/internal/music/requesters");
      assert.deepEqual(await req.json(), { guild_id: GUILD, opened_ms: time.now, user_ids: [ID, OTHER_BOT] });
      return allowed ? Response.json(allowed) : new Response(null, { status: 503 });
    } } as never,
  });
  const update = () => {
    const components = card(ID, BOT, MARKER).components;
    const text = (content: string) => ({ type: 10, content });
    const section = { type: 9, components: [`-# \`03\`・<@${ID}>`, `-# Now playing・<@${ID}>`, `-# Community Radio · from <@${ID}>'s favorites`].map(text),
      accessory: { type: 11, media: { url: "https://example.com/cover.png" } } };
    components[0]!.components.push(section as never, text(`**Track** - Artist\n-# \`04\`・<@${OTHER_BOT}>`) as never);
    return { marker: MARKER, create: true, opened_ms: time.now, body: { components }, fallback: null };
  };
  await music.lease(GUILD, CHANNEL);
  assert.equal((await music.publishCard(1, 1, update())).status, 204);
  assert.match(JSON.stringify(calls[0]?.body), new RegExp(`<@${ID}>`));
  allowed = [OTHER_BOT];
  assert.equal((await music.publishCard(1, 1, update())).status, 204);
  const edit = JSON.stringify(calls[1]?.body);
  assert.ok(!edit.includes(ID) && edit.includes(`<@${OTHER_BOT}>`));
  assert.ok(edit.includes("Community Radio · from a member's favorites"));
  allowed = null;
  assert.equal((await music.publishCard(1, 1, update())).status, 204);
  assert.ok(!/<@\d/.test(JSON.stringify(calls[2]?.body)), "an unavailable check hides every tag");
  assert.deepEqual(calls.map(({ body }) => body?.allowed_mentions), [{ parse: [] }, { parse: [] }, { parse: [] }]);
});

test("queue replies attach only allowed requesters and hide tags on failure, mismatch, or timeout", async (t) => {
  const key = Buffer.alloc(32, 7);
  const memberA = "300000000000000001";
  const memberB = "300000000000000002";
  const songs = Array.from({ length: 3 }, (_, index) => `10000000-0000-4000-8000-00000000000${index}`);
  const db = new DatabaseSync(":memory:");
  t.after(() => db.isOpen && db.close());
  const realNow = Date.now;
  const startReal = realNow();
  const baseNow = 1_800_000_000_000;
  const now = () => baseNow + (realNow() - startReal);
  t.mock.method(Date, "now", now);
  t.mock.method(globalThis, "fetch", async (input: string | URL) => {
    const mbid = new URL(input).pathname.split("/").at(-1)!;
    return Response.json({ mbid, title: `Song ${mbid.at(-1)}`, artist: "Artist", duration_ms: 1000 });
  });
  let statusRequesters: (string | null)[] = [memberA, memberB, null];
  let requesterCalls = 0;
  let lookup: (req: Request) => Promise<Response> = async () => Response.json([memberA]);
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
    MUSIC_POOL_SIZE: "1", MUSIC_GUILD_ID: GUILD, MUSIC_CONTROL_HMAC: key.toString("hex"),
    NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_API_KEY: "ntk_fixture",
    GUILD_MUSIC: { idFromName: (name: string) => ({ name }) },
    MUSIC_BOT: { getByName: () => ({
      command: async () => Response.json({ current: songs[0], position_ms: 0, upcoming: songs, requesters: statusRequesters, opened_ms: baseNow }),
    }) },
    TWO_BOT: { fetch: async (req: Request) => {
      assert.equal(new URL(req.url).pathname, "/internal/music/requesters");
      requesterCalls++;
      return lookup(req);
    } },
  } as unknown as MusicEnv;
  const music = new GuildMusic({ storage, id: { equals: (other: { name: string }) => other.name === GUILD } } as unknown as DurableObjectState, env);
  await music.lease(GUILD, CHANNEL);
  const queue = (windowMs = 8_000) => {
    const body = JSON.stringify({ guild_id: GUILD, channel_id: CHANNEL, member_id: memberA, action: "queue", page: 1, expires_at_ms: now() + windowMs });
    const time = Math.floor(now() / 1000);
    const nonce = randomBytes(16);
    const u64 = (value: number) => {
      const bytes = Buffer.alloc(8);
      bytes.writeBigUInt64BE(BigInt(value));
      return bytes;
    };
    const mac = createHmac("sha256", key).update("two-music-control-v1\x01");
    for (const field of ["POST", SESSION_ROUTE]) mac.update(u64(Buffer.byteLength(field))).update(field);
    mac.update(createHash("sha256").update(body).digest()).update(u64(time)).update(nonce);
    return music.fetch(new Request(`https://two-music.internal${SESSION_ROUTE}`, {
      method: "POST", body,
      headers: { "x-music-timestamp": String(time), "x-music-nonce": nonce.toString("hex"), "x-music-signature": mac.digest("hex") },
    }));
  };
  const expected = songs.map((mbid, index) => ({ mbid, title: `Song ${index}`, artist: "Artist" }));

  const allowed = await queue();
  assert.equal(allowed.status, 200);
  assert.deepEqual(await allowed.json(), {
    kind: "queue", page: 1, pages: 1, songs: [{ ...expected[0]!, requester: memberA }, expected[1]!, expected[2]!],
  });
  assert.equal(requesterCalls, 1);

  lookup = async () => new Response(null, { status: 503 });
  const failed = await queue();
  assert.equal(failed.status, 200);
  assert.deepEqual(await failed.json(), { kind: "queue", page: 1, pages: 1, songs: expected });
  assert.equal(requesterCalls, 2);

  statusRequesters = [memberA];
  const mismatched = await queue();
  assert.equal(mismatched.status, 200);
  assert.deepEqual(await mismatched.json(), { kind: "queue", page: 1, pages: 1, songs: expected });
  assert.equal(requesterCalls, 2, "mismatched requester lengths skip the deletion check");

  // Keep the event loop ref'd while AbortSignal.timeout fires (Node 22 unrefs it).
  const pendingTimers: ReturnType<typeof setTimeout>[] = [];
  const pendingLookups: (() => void)[] = [];
  t.after(() => {
    for (const timer of pendingTimers) clearTimeout(timer);
    for (const done of pendingLookups) done();
  });
  statusRequesters = [memberA, memberB, null];
  lookup = () => new Promise<Response>((resolve) => {
    const settle = () => resolve(new Response(null, { status: 503 }));
    pendingLookups.push(settle);
    pendingTimers.push(setTimeout(settle, 5_000));
  });
  const tightStart = realNow();
  const tight = await queue(650);
  assert.equal(tight.status, 200);
  assert.ok(realNow() - tightStart < 550, "lookup stops with time left before the request deadline");
  assert.deepEqual(await tight.json(), { kind: "queue", page: 1, pages: 1, songs: expected });

  const cappedStart = realNow();
  const capped = await queue(8_000);
  assert.equal(capped.status, 200);
  assert.ok(realNow() - cappedStart < 2_500, "lookup is capped near 1.5s rather than waiting for the full request window");
  assert.deepEqual(await capped.json(), { kind: "queue", page: 1, pages: 1, songs: expected });
});

test("an ended card keeps its buttons and restores once, only for a member in voice who may use music there", async (t) => {
  const USER = "500000000000000001", SONG = "10000000-0000-4000-8000-000000000001";
  let voice: string | null = null;
  let overwrites = [deny(USER, 1)];
  const enqueued: unknown[] = [];
  const { music, time, fire, calls } = setup(t, ({ method, path }) => {
    if (method === "PATCH") return Response.json(card(ID, BOT, MARKER));
    return discordAnswer(`https://discord.com/api/v10${path}`, { guild: GUILD, voice: { [USER]: voice }, overwrites: { [CHANNEL]: overwrites } })
      ?? new Response(null, { status: 500 });
  }, undefined, {
    NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_API_KEY: "ntk_fixture", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com",
    MUSIC_BOT: { getByName: () => ({ enqueue: async (...args: unknown[]) => (enqueued.push(args[2]), 204) }) },
  });
  await music.lease(GUILD, CHANNEL);
  await music.cardBegin(1, 1, MARKER);
  await music.cardSettled(1, 1, MARKER, ID);
  const body = { components: [{ type: 2, custom_id: `twm:${MARKER}:4:restore` }] };
  assert.equal((await music.publishCard(1, 1, { marker: MARKER, create: false, body, fallback: null, restore: [[SONG, 1000]] })).status, 204);
  await music.release(1, 1);
  time.now += ENDED_CARD_MS - 1;
  await fire();
  assert.deepEqual(deletes(calls), []);
  let presses = 0;
  const press = (action: string) => music.press({ id: String(++presses), until: time.now + MINUTE, identity: 1, guild: GUILD,
    channel: CHANNEL, message: ID, user: USER, roles: [], permissions: "0", customId: `twm:${MARKER}:4:${action}` });
  assert.equal(await press("restore"), NOT_IN_VOICE);
  voice = CHANNEL;
  for (const action of ["restore", "join", "autoplay"]) assert.equal(await press(action), notPermitted(CHANNEL));
  overwrites = [];
  assert.equal(await press("autoplay"), STAFF_ONLY);
  assert.deepEqual(await press("restore"), { message: `Restored 1 song in <#${CHANNEL}>.` });
  assert.deepEqual(enqueued, [SONG]);
  assert.equal(await press("restore"), ENDED);
});

/** Two rooms' ended cards, each with a Start Autoplay that a member of server staff can press. */
async function autoplayStarts(t: TestContext) {
  const USER = "500000000000000001", MANAGE_GUILD = String(1n << 5n);
  const rooms = [{ channel: CHANNEL, marker: MARKER, message: ID }, { channel: "200000000000000002", marker: NEWER, message: "300000000000000002" }] as const;
  let voice: string = CHANNEL;
  const joins: Record<string, () => Promise<number>> = {};
  const { music, time } = setup(t, ({ method, path }) => {
    if (method === "PATCH") return new Response(null, { status: 204 });
    return discordAnswer(`https://discord.com/api/v10${path}`, { guild: GUILD, voice: { [USER]: voice } }) ?? new Response(null, { status: 500 });
  }, undefined, {
    MUSIC_BOT_TOKEN_2: "token-two", MUSIC_BOT_APP_2: OTHER_BOT,
    NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_API_KEY: "ntk_fixture", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com",
    MUSIC_BOT: { getByName: () => ({ join: async (room: { channel: string }) => joins[room.channel]!() }) },
  });
  for (const [index, { channel, marker, message }] of rooms.entries()) {
    await music.lease(GUILD, channel);
    await music.cardBegin(index + 1, 1, marker);
    await music.cardSettled(index + 1, 1, marker, message);
    const body = { components: [{ type: 2, custom_id: `twm:${marker}:4:autoplay` }] };
    assert.equal((await music.publishCard(index + 1, 1, { marker, create: false, body, fallback: null, restore: [] })).status, 204);
  }
  for (const index of rooms.keys()) await music.release(index + 1, 1);
  let presses = 0;
  /** Presses Start Autoplay in room 0 or 1; `join` is the player's answer, after whatever happens while it starts. */
  const start = (index: 0 | 1, join: () => Promise<number>) => {
    const { channel, marker, message } = rooms[index];
    joins[channel] = join;
    voice = channel;
    return music.press({ id: String(++presses), until: time.now + MINUTE, identity: index + 1, guild: GUILD, channel, message, user: USER,
      roles: [], permissions: MANAGE_GUILD, customId: `twm:${marker}:4:autoplay` });
  };
  const mode = async () => (await music.settings()).autoplay_mode;
  const started = (index: 0 | 1) => ({ message: `Autoplay is on: playing members' favorites in <#${rooms[index].channel}>.` });
  return { music, start, mode, started };
}

test("a staff Start Autoplay whose Join fails leaves the server's autoplay setting as it was", async (t) => {
  const { music, start, mode, started } = await autoplayStarts(t);
  // The player answers 403 when the member moved away or lost permission, 503 when Discord could not confirm.
  for (const was of ["off", "similar", "radio"] as const) {
    await music.updateSettings(GUILD, { autoplay_mode: was });
    for (const status of [403, 503]) {
      assert.equal(await start(0, async () => status), UNAVAILABLE);
      assert.equal(await mode(), was, `${status} from ${was}`);
    }
  }
  await music.updateSettings(GUILD, { autoplay_mode: "off" });
  let joining: string | undefined;
  assert.deepEqual(await start(0, async () => {
    joining = await mode();
    return 204;
  }), started(0));
  assert.equal(joining, "off", "no room gets radio before a player took the Join");
  assert.equal(await mode(), "radio");
});

test("a failed Start Autoplay keeps the autoplay choice staff made while its player started", async (t) => {
  for (const [was, choice] of [["radio", "off"], ["off", "similar"], ["off", "radio"]] as const) {
    await t.test(`${was}, then staff choose ${choice}`, async (t) => {
      const { music, start, mode } = await autoplayStarts(t);
      await music.updateSettings(GUILD, { autoplay_mode: was });
      assert.equal(await start(0, async () => {
        await music.updateSettings(GUILD, { autoplay_mode: choice });
        return 403;
      }), UNAVAILABLE);
      assert.equal(await mode(), choice);
    });
  }
});

test("a failed Start Autoplay leaves autoplay on for another room whose start succeeded meanwhile", async (t) => {
  const { start, mode, started } = await autoplayStarts(t);
  let otherRoomReply: Awaited<ReturnType<typeof start>> | undefined;
  const failed = await start(0, async () => {
    otherRoomReply = await start(1, async () => 204);
    return 403;
  });
  assert.deepEqual([otherRoomReply, failed], [started(1), UNAVAILABLE]);
  assert.equal(await mode(), "radio");
});

test("overlapping Start Autoplays that all fail put the first setting back", async (t) => {
  const { start, mode } = await autoplayStarts(t);
  const failFirst = Promise.withResolvers<number>();
  let first: ReturnType<typeof start> | undefined;
  await new Promise<void>((starting) => { first = start(0, () => (starting(), failFirst.promise)); });
  let firstReply: Awaited<ReturnType<typeof start>> | undefined;
  const lastReply = await start(1, async () => {
    failFirst.resolve(403);
    firstReply = await first;
    return 403;
  });
  assert.deepEqual([firstReply, lastReply], [UNAVAILABLE, UNAVAILABLE]);
  assert.equal(await mode(), "off");
});

test("card publishing fences the lease, records the create and edits with one fallback", async (t) => {
  let patches = 0;
  const { music, calls, cards } = setup(t, ({ method, body, auth }) => {
    assert.equal(auth, "Bot token-one");
    assert.deepEqual(body?.allowed_mentions, { parse: [] });
    assert.equal(body?.flags, 1 << 15);
    if (method === "POST") {
      assert.equal(cards()[0]?.state, "unresolved");
      assert.equal(body?.nonce, MARKER);
      assert.equal(body?.enforce_nonce, true);
      return Response.json(card(ID, BOT, MARKER));
    }
    assert.equal(method, "PATCH");
    assert.equal(body?.nonce, undefined);
    return new Response(null, { status: ++patches === 1 ? 400 : 204 });
  });
  await music.lease(GUILD, CHANNEL);
  const body = { components: card(ID, BOT, MARKER).components };
  const update = { marker: MARKER, create: true, body, fallback: null };
  assert.deepEqual(await music.publishCard(1, 2, update), { status: 409 });
  assert.equal((await music.publishCard(1, 1, update)).status, 204);
  assert.equal(cards()[0]?.state, "created");
  assert.equal((await music.publishCard(1, 1, { ...update, create: false, fallback: body })).status, 204);
  await music.release(1, 1);
  assert.deepEqual(await music.publishCard(1, 1, update), { status: 409 });
  assert.deepEqual(calls.map(({ method, path }) => [method, path]), [["POST", `/channels/${CHANNEL}/messages`],
    ["PATCH", `/channels/${CHANNEL}/messages/${ID}`], ["PATCH", `/channels/${CHANNEL}/messages/${ID}`]]);
});

test("an ambiguous create stays eligible for cleanup even after a retry finds its edit target", async (t) => {
  let tries = 0;
  const { music, cards, calls } = setup(t, ({ method }) => {
    if (method === "PATCH") return new Response(null, { status: 204 });
    if (++tries === 1) return Response.json(card(ID, OTHER_BOT, MARKER));
    return Response.json(card(ID, BOT, MARKER));
  });
  await music.lease(GUILD, CHANNEL);
  const body = { components: card(ID, BOT, MARKER).components };
  const update = { marker: MARKER, create: true, body, fallback: null };
  assert.equal((await music.publishCard(1, 1, update)).status, 502);
  assert.equal((await music.publishCard(1, 1, update)).status, 204);
  assert.equal(cards()[0]?.state, "unresolved");
  assert.equal((await music.publishCard(1, 1, { ...update, create: false })).status, 204);
  assert.deepEqual(calls.map(({ method }) => method), ["POST", "POST", "PATCH"]);
});

test("the nonce window closes on an ambiguous create even while the lease renews", async (t) => {
  const { music, time, calls } = setup(t, () => new Response(null, { status: 503 }));
  await music.lease(GUILD, CHANNEL);
  const body = { components: card(ID, BOT, MARKER).components };
  const update = { marker: MARKER, create: true, body, fallback: null };
  assert.equal((await music.publishCard(1, 1, update)).status, 503);
  time.now += MINUTE;
  assert.equal(await music.renew(1, 1), true);
  time.now += MINUTE;
  assert.equal((await music.publishCard(1, 1, update)).status, 409);
  assert.equal(calls.length, 1);
});

test("an in-flight create blocks another writer and suppresses fallback after release", async (t) => {
  let firstWrite!: () => void;
  const started = new Promise<void>((resolve) => { firstWrite = resolve; });
  let rejected!: (response: Response) => void;
  const pending = new Promise<Response>((resolve) => { rejected = resolve; });
  const { music, calls, cards } = setup(t, () => { firstWrite(); return pending; });
  await music.lease(GUILD, CHANNEL);
  const body = { components: card(ID, BOT, MARKER).components };
  const update = { marker: MARKER, create: true, body, fallback: body };
  const first = music.publishCard(1, 1, update);
  await started;
  assert.deepEqual(await music.publishCard(1, 1, update), { status: 429, after: "1" });
  await music.release(1, 1);
  rejected(new Response(null, { status: 400 }));
  assert.equal((await first).status, 409);
  assert.equal(calls.length, 1);
  assert.equal(cards()[0]?.state, "unresolved");
});

test("resending a card clears a tag an in-flight edit put back, survives repeated erasure and stops with the lease", async (t) => {
  const erased = new Set<string>();
  const checks: boolean[] = [];
  let shown = "", hold: Promise<void> | undefined;
  const { music, calls, time } = setup(t, async ({ method, body }) => {
    await hold;
    shown = JSON.stringify(body);
    return method === "POST" ? Response.json(card(ID, BOT, MARKER)) : new Response(null, { status: 204 });
  }, undefined, {
    MUSIC_CONTROL_HMAC: "01".repeat(32),
    TWO_BOT: { fetch: async (req: Request) => {
      const { user_ids, refresh } = await req.json() as { user_ids: string[]; refresh?: boolean };
      checks.push(refresh === true);
      return Response.json(user_ids.filter((id) => !erased.has(id)));
    } } as never,
  });
  const send = async (refresh = true) => {
    const components = card(ID, BOT, MARKER).components;
    components[0]!.components.push({ type: 10, content: `-# \`01\`・<@${ID}>\n-# \`02\`・<@${OTHER_BOT}>` } as never);
    const body = JSON.stringify({ marker: MARKER, create: !refresh, refresh, opened_ms: time.now, body: { components }, fallback: null });
    const update = await cardUpdate(new Request("https://music.internal/card", { method: "POST", body }));
    assert.ok(update);
    return (await music.publishCard(1, 1, update)).status;
  };
  await music.lease(GUILD, CHANNEL);
  assert.equal(await send(false), 204);
  assert.ok(shown.includes(`<@${ID}>`));

  let land = () => {};
  hold = new Promise((resolve) => { land = resolve; });
  const stale = send();
  while (calls.length < 2) await new Promise(setImmediate);
  erased.add(ID);
  assert.equal(await send(), 429, "a resend never overtakes the edit in flight");
  land();
  hold = undefined;
  assert.equal(await stale, 204);
  assert.ok(shown.includes(`<@${ID}>`), "the edit was checked before the erasure");

  for (const gone of [ID, ID, OTHER_BOT]) {
    erased.add(gone);
    assert.equal(await send(), 204);
    assert.ok(!shown.includes(`<@${ID}>`));
    assert.equal(shown.includes(`<@${OTHER_BOT}>`), !erased.has(OTHER_BOT));
  }

  assert.deepEqual(checks, [false, true, true, true, true]);
  const before = calls.length;
  await music.release(1, 1);
  assert.equal(await send(), 409);
  assert.equal(calls.length, before, "a late resend never reaches Discord");
});

test("a card is recorded before its create, deleted by its verified ID when the lease ends, and a duplicate found by marker", async (t) => {
  const dup = [card(sf(9), BOT, MARKER)];
  const { music, calls, state, fire, cards, time, drain } = setup(t, discord((call) => {
    if (call.method === "GET" && call.path === `/channels/${CHANNEL}/messages/${ID}`) return Response.json(card(ID, BOT, MARKER));
    if (history(call)) return Response.json(dup.splice(0));
  }));
  assert.deepEqual(await music.lease(GUILD, CHANNEL), { identity: 1, epoch: 1 });
  await assert.rejects(music.cardBegin(1, 1, "ABCDEFGHIJ0123456789"), /invalid marker/);
  await assert.rejects(music.cardBegin(1, 1, "twm:abcdefghij012345"), /invalid marker/);
  assert.equal(await music.cardBegin(1, 2, MARKER), false);
  assert.equal(await music.cardBegin(1, 1, MARKER), true);
  assert.equal(await music.cardBegin(1, 1, MARKER), true);
  assert.equal(await music.cardBegin(2, 1, MARKER), false);
  await assert.rejects(music.cardSettled(1, 1, MARKER, "1 OR 1=1"), /invalid message/);
  await music.cardSettled(1, 1, MARKER, ID);
  await music.cardSettled(1, 1, MARKER, "300000000000000009");
  time.now += 1000;
  await music.release(1, 1);
  assert.equal(state.alarm, time.now);
  assert.equal(await music.cardBegin(1, 1, NEWER), false);
  await fire();
  assert.deepEqual(calls.map((call) => `${call.method} ${call.path}`), [
    "GET /users/@me", `GET /channels/${CHANNEL}/messages/${ID}`, `DELETE /channels/${CHANNEL}/messages/${ID}`,
  ]);
  await fire();
  assert.deepEqual(deletes(calls), [ID, sf(9)]);
  assert.equal(cards().length, 1);
  await drain();
  assert.ok(calls.every((call) => call.auth === "Bot token-one"));
  assert.deepEqual(cards(), []);
  assert.equal(state.alarm, null);
});

test("retiring a card clears its pre-claimed retry alarm, or re-arms to the next pending work", async (t) => {
  // 1. Only card retired with nothing else pending: alarm is cancelled immediately.
  {
    const { fire, cards, state, ended, drain } = setup(t, discord((call) => (history(call) ? Response.json([]) : undefined)));
    await ended(null);
    await fire();
    assert.equal(cards().length, 1);
    await drain();
    assert.deepEqual(cards(), []);
    assert.equal(state.alarm, null);
  }
  // 2. One card retired while another card is due later than the pre-claimed retry: alarm moves forward.
  {
    const db = new DatabaseSync(":memory:");
    const { music, fire, cards, state, time } = setup(t, discord((call) => (history(call) ? Response.json([]) : undefined)), db);
    await music.lease(GUILD, CHANNEL);
    await music.cardBegin(1, 1, MARKER);
    await music.cardSettled(1, 1, MARKER, null);
    await music.cardBegin(1, 1, NEWER);
    await music.release(1, 1);
    const later = time.now + SETTLED_MS;
    // Mark MARKER ready for retirement on this alarm while NEWER is deferred beyond the 2-minute pre-claim.
    db.prepare("UPDATE cards SET proofs = 1, due = ? WHERE marker = ?").run(time.now, MARKER);
    db.prepare("UPDATE cards SET due = ? WHERE marker = ?").run(later, NEWER);
    await fire();
    assert.deepEqual(cards().map((row) => row.marker), [NEWER]);
    assert.equal(state.alarm, later);
  }
  // 3. Last card retired while a scrobbler outbox item is queued later: scrobbler alarm is preserved.
  {
    const db = new DatabaseSync(":memory:");
    const { fire, cards, state, time, ended } = setup(t, discord((call) => (history(call) ? Response.json([]) : undefined)),
      db, { LISTENBRAINZ_TOKEN: "fixture-token" });
    await ended(null);
    const scrobbleDue = time.now + 10 * MINUTE;
    db.prepare("INSERT INTO scrobble_outbox (play_uuid, queued_at, payload) VALUES (?, ?, ?)")
      .run("10000000-0000-4000-8000-000000000099", time.now, "{}");
    db.prepare("UPDATE scrobble_retry SET due = ? WHERE id = 1").run(scrobbleDue);
    db.prepare("UPDATE cards SET proofs = 1, due = ? WHERE marker = ?").run(time.now, MARKER);
    await fire();
    assert.deepEqual(cards(), []);
    assert.equal(state.alarm, scrobbleDue);
  }
  // 4. Last card retired while a scrobbler outbox item is queued earlier than the pre-claimed retry: scrobbler alarm is kept.
  {
    const db = new DatabaseSync(":memory:");
    const { fire, cards, state, time, ended } = setup(t, discord((call) => (history(call) ? Response.json([]) : undefined)),
      db, { LISTENBRAINZ_TOKEN: "fixture-token" });
    await ended(null);
    const scrobbleDue = time.now + 30_000;
    db.prepare("INSERT INTO scrobble_outbox (play_uuid, queued_at, payload) VALUES (?, ?, ?)")
      .run("10000000-0000-4000-8000-000000000098", time.now, "{}");
    db.prepare("UPDATE scrobble_retry SET due = ? WHERE id = 1").run(scrobbleDue);
    db.prepare("UPDATE cards SET proofs = 1, due = ? WHERE marker = ?").run(time.now, MARKER);
    await fire();
    assert.deepEqual(cards(), []);
    assert.equal(state.alarm, scrobbleDue);
  }
});

test("a reported ID that is missing or not this card is never deleted; the card is found by marker instead", async (t) => {
  const select = { ...card(ID, BOT, MARKER), components: [{ type: 1, components: [{ type: 3, custom_id: `twm:${MARKER}:3:pause` }] }] };
  const unknown = { ...card(ID, BOT, MARKER), components: [{ type: 2, custom_id: `twm:${MARKER}:3:dance` }] };
  const overflow = { ...card(ID, BOT, MARKER), components: [{ type: 2, custom_id: `twm:${MARKER}:18446744073709551616:pause` }] };
  for (const reply of [() => Response.json(card(ID, OTHER_BOT, MARKER)), () => Response.json(select), () => Response.json(unknown), () => Response.json(overflow),
    () => missing(10008)]) {
    const copy = [card(sf(2), BOT, MARKER)];
    const { calls, fire, cards, ended, drain } = setup(t, discord((call) => {
      if (call.method === "GET" && call.path === `/channels/${CHANNEL}/messages/${ID}`) return reply();
      if (history(call)) return Response.json(copy.splice(0));
    }));
    await ended(ID);
    await fire();
    assert.deepEqual(cards().map((row) => row.state), ["created"]);
    await drain();
    assert.deepEqual(deletes(calls), [sf(2)]);
    assert.deepEqual(cards(), []);
  }
});

test("every copy of an unresolved card is deleted by exact marker and author, and the record waits for a pass after the create settles", async (t) => {
  const page = [
    card(sf(6), BOT, MARKER),
    card(sf(5), BOT, NEWER),
    card(sf(4), OTHER_BOT, MARKER),
    { id: sf(2), channel_id: CHANNEL, author: { id: "500000000000000001" }, content: `twm:${MARKER}:3:pause` },
    card(sf(1), BOT, MARKER),
  ];
  const pages = [page, [card(sf(7), BOT, MARKER)]];
  const { calls, fire, cards, time, state, ended, drain } = setup(t, discord((call) => (history(call) ? Response.json(pages.shift() ?? []) : undefined)));
  const started = time.now;
  await ended();
  await fire();
  const boundary = (BigInt(started - MINUTE) - 1_420_070_400_000n) << 22n;
  assert.equal(calls.filter(history).map((call) => call.path).join(), `/channels/${CHANNEL}/messages?limit=100&after=${boundary}`);
  assert.deepEqual(deletes(calls), [sf(6), sf(1)]);
  assert.deepEqual(cards().map((row) => row.state), ["unresolved"]);
  time.now = state.alarm!;
  await fire();
  time.now = started + SETTLED_MS;
  await drain();
  assert.deepEqual(deletes(calls), [sf(6), sf(1), sf(7)]);
  assert.deepEqual(cards(), []);
});

test("an ambiguous create is scanned in pages and retired only after it settles and a later readable scan finds nothing", async (t) => {
  const full = Array.from({ length: 100 }, (_, index) => card(sf(index + 1), BOT, NEWER));
  const last = sf(100);
  const pages: unknown[][] = [full];
  const { calls, fire, cards, state, time, ended } = setup(t, discord((call) => (history(call) ? Response.json(pages.shift() ?? []) : undefined)));
  const started = time.now;
  await ended();
  time.now += 1000;
  await fire();
  assert.equal(state.alarm, time.now);
  assert.equal(cards()[0]!.cursor, last);
  await fire();
  assert.ok(calls.filter(history).at(-1)!.path.endsWith(`after=${last}`));
  // A first empty scan cannot prove absence: Discord may still finish the create.
  assert.deepEqual(cards().map((row) => row.state), ["unresolved"]);
  assert.equal(state.alarm, started + SETTLED_MS);
  time.now = started + SETTLED_MS;
  await fire();
  assert.equal(cards()[0]!.state, "unresolved");
  time.now += MINUTE;
  await fire();
  assert.deepEqual(cards(), []);
  assert.equal(calls.filter(history).length, 4);
  assert.deepEqual(deletes(calls), []);
});

test("a scan without permission to read history, before or after its pages, is a failure, never proof of absence", async (t) => {
  const overwrites: unknown[] = [{ id: GUILD, type: 0, allow: "0", deny: String(1n << 16n) }];
  const full = Array.from({ length: 100 }, (_, index) => card(sf(index + 1), BOT, NEWER));
  const { calls, fire, cards, state, time, ended } = setup(t, discord((call) => (history(call) ? Response.json(full) : undefined), overwrites));
  await ended(null);
  await fire();
  assert.deepEqual(calls.filter(history), []);
  assert.deepEqual(cards().map((row) => [row.state, row.failures]), [["failed", 1]]);
  overwrites.length = 0;
  time.now = state.alarm!;
  await fire();
  overwrites.push({ id: GUILD, type: 0, allow: "0", deny: String(1n << 16n) });
  full.length = 0;
  time.now = state.alarm!;
  await fire();
  assert.deepEqual(cards().map((row) => [row.state, row.failures]), [["failed", 2]]);
});

test("only Discord's Unknown Channel retires a card's record; any other 404 is a failure", async (t) => {
  for (const [reply, left] of [[() => missing(10003), 0], [() => new Response(null, { status: 404 }), 1], [() => missing(50001), 1]] as const) {
    const { fire, cards, ended } = setup(t, (call) => (call.path === "/users/@me" ? Response.json({ id: BOT })
      : call.path.startsWith(`/guilds/`) ? Response.json({ owner_id: OTHER_BOT, roles: [] }) : reply()));
    await ended(null);
    await fire();
    assert.equal(cards().length, left);
  }
});

test("a history page that does not advance or is malformed is a failure, not an endless or finished scan", async (t) => {
  const stripped = { id: sf(1), channel_id: CHANNEL, author: { id: BOT } };
  const elsewhere = card(sf(1), BOT, MARKER, "200000000000000002");
  const listed = { ...card(sf(1), BOT, MARKER), author: { id: [BOT] } };
  for (const page of [Array.from({ length: 100 }, () => card(ID, BOT, NEWER)), [{}], [stripped], [elsewhere], [listed], null]) {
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
    if (call.method === "DELETE") return status === 404 ? missing(10008) : new Response(null, { status });
    if (history(call)) return Response.json([]);
  });
  const { fire, cards, state, time, ended, drain } = setup(t, async (call) => {
    await hold;
    return reply(call);
  });
  const errors: string[] = [];
  // Only the cleanup event: Node may also report its SQLite warning through console.error.
  t.mock.method(console, "error", (line: unknown) => String(line).includes("music_card_cleanup_exhausted") && errors.push(String(line)));
  await ended(ID);
  const endedAt = time.now;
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
  status = 404;
  time.now += DAY;
  await fire();
  await drain();
  assert.deepEqual(cards(), []);
});

test("the exhausted cleanup alert reaches ops once, after the retry is recorded, and a refusal never stops cleanup", async (t) => {
  const seen: unknown[] = [];
  const rows: unknown[] = [];
  let outcome: () => Response = () => new Response(null, { status: 204 });
  const holder: { cards?: () => unknown } = {};
  const TWO_BOT = { fetch: async (request: Request) => {
    rows.push(holder.cards!());
    seen.push(await request.json());
    return outcome();
  } };
  const reply = discord((call) => {
    if (call.method === "GET" && call.path === `/channels/${CHANNEL}/messages/${ID}`) return Response.json(card(ID, BOT, MARKER));
    if (call.method === "DELETE") return new Response(null, { status: 500 });
    if (history(call)) return Response.json([]);
  });
  const { fire, cards, state, time, ended } = setup(t, reply, undefined, { TWO_BOT, MUSIC_CONTROL_HMAC: "ab".repeat(32) });
  holder.cards = cards;
  t.mock.method(console, "error", () => {});
  t.mock.method(console, "warn", () => {});
  await ended(ID);
  const endedAt = time.now;
  for (let attempt = 0; attempt < 9; attempt++) { time.now = state.alarm!; await fire(); }
  assert.deepEqual(seen, []);
  outcome = () => { throw Error("two-bot is unreachable"); };
  time.now = endedAt + DAY;
  await fire();
  assert.deepEqual(seen, [{ event: "music_card_cleanup_exhausted", guild: GUILD }]);
  const [recorded] = rows[0] as { failures: number; alerted: number; due: number }[];
  assert.deepEqual([recorded!.failures, recorded!.alerted], [10, 1]);
  assert.ok(recorded!.due > time.now, JSON.stringify([recorded, time.now]));
  assert.deepEqual(cards().map((row) => [row.failures, row.alerted]), [[10, 0]]);
  outcome = () => new Response(null, { status: 204 });
  time.now = state.alarm!;
  await fire();
  assert.equal(seen.length, 2);
  assert.deepEqual(cards().map((row) => [row.failures, row.alerted]), [[11, 1]]);
  time.now = state.alarm!;
  await fire();
  assert.equal(seen.length, 2);
});

test("an identity without a token keeps its card record and retries", async (t) => {
  const { music, fire, cards, calls } = setup(t, discord(() => undefined));
  await music.lease(GUILD, CHANNEL);
  await music.lease(GUILD, "200000000000000002");
  await music.cardBegin(2, 1, MARKER);
  await music.cardSettled(2, 1, MARKER, ID);
  await music.release(2, 1);
  await fire();
  assert.deepEqual(calls, []);
  assert.deepEqual(cards().map((row) => row.failures), [1]);
});

test("a cards table from an earlier revision gains its later columns and keeps working", async (t) => {
  const db = new DatabaseSync(":memory:");
  db.exec(`CREATE TABLE cards (marker TEXT PRIMARY KEY, identity INTEGER NOT NULL, epoch INTEGER NOT NULL, channel TEXT NOT NULL,
    started INTEGER NOT NULL, state TEXT NOT NULL, message TEXT, ended INTEGER, due INTEGER, failures INTEGER NOT NULL DEFAULT 0,
    cursor TEXT, scan INTEGER, alerted INTEGER NOT NULL DEFAULT 0)`);
  const { music } = setup(t, discord(() => undefined), db);
  assert.deepEqual(db.prepare("SELECT name FROM pragma_table_info('cards') WHERE name IN ('begun', 'proofs') ORDER BY name").all()
    .map((row) => row.name), ["begun", "proofs"]);
  await music.lease(GUILD, CHANNEL);
  assert.equal(await music.cardBegin(1, 1, MARKER), true);
});

test("the settle window follows the latest begin of a create retried late in a session", async (t) => {
  const { music, fire, cards, state, time, drain } = setup(t, discord((call) => (history(call) ? Response.json([]) : undefined)));
  await music.lease(GUILD, CHANNEL);
  await music.cardBegin(1, 1, MARKER);
  for (let step = 0; step < 90; step++) {
    time.now += 80_000;
    assert.equal(await music.renew(1, 1), true);
  }
  assert.equal(await music.cardBegin(1, 1, MARKER), true);
  const begun = time.now;
  await music.release(1, 1);
  await fire();
  assert.deepEqual(cards().map((row) => row.state), ["unresolved"]);
  assert.equal(state.alarm, begun + SETTLED_MS);
  await drain();
  assert.deepEqual(cards(), []);
});

test("card records are capped per lease", async (t) => {
  const { music } = setup(t, discord(() => undefined));
  await music.lease(GUILD, CHANNEL);
  for (const index of [0, 1, 2, 3]) assert.equal(await music.cardBegin(1, 1, `abcdefghij012345678${index}`), true);
  assert.equal(await music.cardBegin(1, 1, "abcdefghij0123456784"), false);
  assert.equal(await music.cardBegin(1, 1, "abcdefghij0123456783"), true);
});

test("guild music settings default to autoplay off, the cover accent and small art, and persist validated staff changes", async (t) => {
  const { music, make } = setup(t, discord(() => undefined));
  const defaults = { stay_247: false, pause_when_empty: true, autoplay_mode: "off", accent: "cover", small_art: true };
  assert.deepEqual(await music.settings(), defaults);
  const radio = { ...defaults, stay_247: true, autoplay_mode: "radio" };
  assert.deepEqual(await music.updateSettings(GUILD, { stay_247: true, autoplay_mode: "radio" }), radio);
  assert.deepEqual(await music.updateSettings(GUILD, { accent: "off" }), { ...radio, accent: "off" });
  await assert.rejects(music.updateSettings(GUILD, { accent: "red" as "cover" }), /invalid accent/);
  assert.equal((await music.updateSettings(GUILD, { accent: "state" as "cover" })).accent, "cover");
  await music.updateSettings(GUILD, { accent: "off" });
  await assert.rejects(music.updateSettings(GUILD, { autoplay_mode: "yes" as "off" }), /invalid autoplay/);
  await assert.rejects(music.updateSettings("100000000000000002", { stay_247: false }), /invalid guild/);
  await assert.rejects(music.updateSettings(GUILD, { small_art: 0 as unknown as boolean }), /invalid art size/);
  const toggle = { id: "100000000000000077", until: Date.now() + 60_000 };
  assert.equal((await music.toggleSetting(GUILD, "small_art", toggle)).small_art, false);
  assert.equal((await music.toggleSetting(GUILD, "small_art", toggle)).small_art, false, "a press delivered twice flips once");
  assert.deepEqual(await make().settings(), { ...radio, accent: "off", small_art: false });
});

test("a settings change asks each live player to re-read it at once; autoplay and ended players are left alone", async (t) => {
  const refreshed: [string, number][] = [];
  const { music } = setup(t, discord(() => undefined), undefined, {
    MUSIC_BOT: { getByName: (name: string) => ({ refreshSettings: async (epoch: number) => { refreshed.push([name, epoch]); } }) },
  });
  const { identity, epoch } = (await music.lease(GUILD, CHANNEL)) as { identity: number; epoch: number };
  await music.updateSettings(GUILD, { autoplay_mode: "off" });
  assert.deepEqual(refreshed, []);
  await music.updateSettings(GUILD, { small_art: false });
  await music.updateSettings(GUILD, { stay_247: false });
  assert.deepEqual(refreshed, [[`${GUILD}:${identity}`, epoch], [`${GUILD}:${identity}`, epoch]]);
  assert.equal((await music.updateSettings(GUILD, { pause_when_empty: true })).stay_247, true, "Auto Pause on turns 24/7 on");
  await music.release(identity, epoch);
  await music.updateSettings(GUILD, { small_art: true });
  assert.equal(refreshed.length, 3);
});

test("a cleanup 429 waits out a valid Retry-After across a reload, then deletes only the ended card", async (t) => {
  let limit: string | null = "600";
  const page = [card(sf(1), OTHER_BOT, MARKER), card(sf(2), BOT, NEWER), card(sf(3), BOT, MARKER)];
  const { make, calls, state, time, cards, ended } = setup(t, discord((call) => {
    if (call.method === "GET" && call.path === `/channels/${CHANNEL}/messages/${ID}`) return Response.json(card(ID, BOT, MARKER));
    if (call.method === "DELETE" && limit !== null) {
      time.now += 30_000; // Retry-After counts from the 429's arrival, not the alarm's start
      return Response.json({ retry_after: 600 }, { status: 429, headers: { "retry-after": limit } });
    }
    if (history(call)) return Response.json(page.splice(0));
  }));
  await ended(ID);
  const first = time.now;
  let music = make();
  const fire = () => { state.alarm = null; return music.alarm(); };
  await fire();
  assert.deepEqual(deletes(calls), [ID]);
  assert.deepEqual(cards().map((row) => [row.failures, row.due]), [[1, first + 30_000 + 10 * MINUTE]]);
  assert.equal(state.alarm, first + 30_000 + 10 * MINUTE);
  music = make();
  time.now = first + 2 * MINUTE;
  const count = calls.length;
  await fire();
  assert.equal(calls.length, count);
  assert.equal(state.alarm, first + 30_000 + 10 * MINUTE);
  limit = null;
  for (let wake = 0; wake < 8 && cards().length; wake++) {
    time.now = Math.max(time.now, state.alarm!);
    await fire();
  }
  assert.deepEqual(cards(), []);
  assert.deepEqual(deletes(calls), [ID, ID, sf(3)]);
});

test("malformed Retry-After timing on a cleanup 429 keeps the existing backoff", async (t) => {
  for (const header of [null, "", "soon", "-5", "1e3", "0", "86401", "Wed, 21 Oct 2026 07:28:00 GMT"]) {
    const { fire, cards, state, time, ended } = setup(t, discord((call) => (call.path === "/users/@me"
      ? new Response(null, { status: 429, headers: header === null ? {} : { "retry-after": header } }) : undefined)));
    await ended(ID);
    await fire();
    assert.deepEqual(cards().map((row) => row.failures), [1], String(header));
    assert.equal(state.alarm, time.now + 2 * MINUTE, String(header));
  }
});

test("a rate-limited read defers the identity's other due cards without another request", async (t) => {
  const { music, calls, cards, fire, time } = setup(t, discord((call) => (call.method === "GET" && call.path.startsWith(`/channels/${CHANNEL}/messages/`)
    ? new Response(null, { status: 429, headers: { "retry-after": "600" } }) : undefined)));
  await music.lease(GUILD, CHANNEL);
  for (const marker of [MARKER, NEWER]) {
    await music.cardBegin(1, 1, marker);
    await music.cardSettled(1, 1, marker, ID);
  }
  await music.release(1, 1);
  await fire();
  assert.deepEqual(calls.map((call) => call.path), ["/users/@me", `/channels/${CHANNEL}/messages/${ID}`]);
  assert.deepEqual(cards().map((row) => [row.failures, row.due]).sort(), [[0, time.now + 10 * MINUTE], [1, time.now + 10 * MINUTE]]);
});

test("an identity's icons come only from its own application's inventory", () => {
  const [first, second] = Object.keys(emojis) as [string, string];
  const env = { MUSIC_BOT_APP_1: first, MUSIC_BOT_APP_2: second, MUSIC_BOT_APP_3: OTHER_BOT } as unknown as MusicEnv;
  assert.deepEqual(emojiInventory(env, 1), emojis[first as keyof typeof emojis]);
  assert.deepEqual(emojiInventory(env, 2), emojis[second as keyof typeof emojis]);
  assert.notDeepEqual(emojiInventory(env, 1), emojiInventory(env, 2));
  assert.deepEqual(emojiInventory(env, 3), {});
  assert.deepEqual(emojiInventory(env, 4), {});
});

const KIB = 1024;
const MIB = 1024 * KIB;
const EVERYONE = { id: GUILD, permissions: READABLE };
const sized = (shape: Record<string, unknown>, bytes: number) => {
  const base = JSON.stringify({ ...shape, pad: "" }).length;
  return JSON.stringify({ ...shape, pad: "a".repeat(bytes - base) });
};
const metered = (total: number, chunk = 64 * KIB) => {
  const seen = { pulled: 0 };
  const body = new ReadableStream<Uint8Array>({
    pull(controller) {
      if (seen.pulled >= total) return controller.close();
      const size = Math.min(chunk, total - seen.pulled);
      seen.pulled += size;
      controller.enqueue(new Uint8Array(size).fill(0x78));
    },
  });
  return { seen, body };
};

// A cleanup that fails past its first day logs the fixed reason at once, so a test can read why it failed.
async function failedReason(t: TestContext, reply: Reply) {
  const errors: { reason: string }[] = [];
  t.mock.method(console, "error", (line: unknown) => String(line).includes("music_card_cleanup_exhausted") && errors.push(JSON.parse(String(line))));
  const run = setup(t, reply);
  await run.ended();
  run.time.now += DAY;
  await run.fire();
  return { ...run, reason: errors[0]?.reason };
}

test("cleanup reads a maximum guild, channel and member and a typical 100-message history page", async (t) => {
  const roles = Array.from({ length: 249 }, (_, index) => ({ id: sf(1000 + index), name: "é".repeat(100), permissions: READABLE, position: index,
    icon: "i".repeat(32), tags: { bot_id: ID } }));
  const emojis = Array.from({ length: 500 }, (_, index) => ({ id: sf(5000 + index), name: "e".repeat(32), roles: [ID, ID], animated: index % 2 === 0,
    user: { id: ID, username: "u".repeat(32), global_name: "é".repeat(32), avatar: "a".repeat(32) } }));
  const guild = { owner_id: OTHER_BOT, roles: [EVERYONE, ...roles], emojis };
  const overwrites = Array.from({ length: 100 }, (_, index) => ({ id: sf(100 + index), type: index % 2, allow: READABLE, deny: "0" }));
  const filler = Array.from({ length: 99 }, (_, index) => ({ id: sf(100 + index), channel_id: CHANNEL, author: { id: "500000000000000001" },
    content: "x".repeat(1000), embeds: [{ type: "rich", title: "t".repeat(70), description: "d".repeat(300), url: `https://example.com/${"p".repeat(100)}` }] }));
  const page = [...filler.slice(0, 50), card(sf(7), BOT, MARKER), ...filler.slice(50)];
  const member = { roles: Array.from({ length: 250 }, (_, index) => sf(2000 + index)) };
  assert.ok(JSON.stringify(guild).length > 150 * KIB && JSON.stringify(guild).length < MIB / 2, "the guild fixture is near the real maximum");
  assert.ok(JSON.stringify(page).length > 100 * KIB && JSON.stringify(page).length < MIB / 2);
  const { calls, fire, cards, ended } = setup(t, discord((call) => {
    if (call.path === `/guilds/${GUILD}`) return Response.json(guild);
    if (call.path === `/guilds/${GUILD}/members/${BOT}`) return Response.json(member);
    if (call.path === `/channels/${CHANNEL}`) return Response.json({ guild_id: GUILD, permission_overwrites: overwrites });
    if (history(call)) return Response.json(page);
  }));
  await ended();
  await fire();
  assert.deepEqual(deletes(calls), [sf(7)]);
  assert.equal(cards()[0]!.failures, 0);
});

test("a Discord read of exactly 1 MiB is accepted", async (t) => {
  const { calls, fire, cards, ended } = setup(t, discord((call) => {
    if (call.path === `/guilds/${GUILD}`) return new Response(sized({ owner_id: OTHER_BOT, roles: [EVERYONE] }, MIB));
    if (history(call)) return Response.json([]);
  }));
  await ended();
  await fire();
  assert.equal(cards()[0]!.failures, 0);
  assert.ok(calls.some(history), "the scan went on past the guild read");
});

test("a Discord read one byte past 1 MiB fails as guild_size and stops the scan", async (t) => {
  const over = await failedReason(t, discord((call) => (call.path === `/guilds/${GUILD}` ? new Response(sized({ owner_id: OTHER_BOT, roles: [EVERYONE] }, MIB + 1)) : undefined)));
  assert.equal(over.reason, "guild_size");
  assert.equal(over.cards()[0]!.failures, 1);
  assert.deepEqual(over.calls.filter(history), []);
});

test("an oversized 200 body is cancelled shortly past the limit, whatever length it declares", async (t) => {
  const stream = metered(256 * MIB);
  const { reason, cards } = await failedReason(t, discord((call) => (call.path === `/guilds/${GUILD}`
    ? new Response(stream.body, { headers: { "content-length": "999" } }) : undefined)));
  assert.equal(reason, "guild_size");
  assert.equal(cards()[0]!.failures, 1);
  assert.ok(stream.seen.pulled > MIB && stream.seen.pulled <= MIB + 256 * KIB, `pulled ${stream.seen.pulled} bytes`);
});

test("multibyte text split across chunk edges is read intact", async (t) => {
  const bytes = new TextEncoder().encode(JSON.stringify({ owner_id: OTHER_BOT, roles: [EVERYONE], note: "é€😀".repeat(500) }));
  const body = () => new ReadableStream<Uint8Array>({ start(controller) {
    for (let at = 0; at < bytes.length; at += 7) controller.enqueue(bytes.slice(at, at + 7));
    controller.close();
  } });
  const { calls, fire, cards, ended } = setup(t, discord((call) => {
    if (call.path === `/guilds/${GUILD}`) return new Response(body());
    if (history(call)) return Response.json([]);
  }));
  await ended();
  await fire();
  assert.equal(cards()[0]!.failures, 0);
  assert.ok(calls.some(history), "the scan went on past the guild read");
});

test("an empty 200 body is a JSON failure, not a size failure", async (t) => {
  const { reason, cards } = await failedReason(t, discord((call) => (call.path === `/guilds/${GUILD}` ? new Response(null, { status: 200 }) : undefined)));
  assert.equal(reason, "guild_json");
  assert.equal(cards()[0]!.failures, 1);
});

test("a 404 body past 4 KiB is not trusted as gone, and one of exactly 4 KiB still is", async (t) => {
  const unknown = { code: 10003, message: "Unknown Channel" };
  const over = await failedReason(t, discord((call) => (call.path === `/channels/${CHANNEL}`
    ? new Response(sized(unknown, 4 * KIB + 1), { status: 404 }) : undefined)));
  assert.equal(over.reason, "channel_404");
  assert.equal(over.cards().length, 1, "the card is kept for a retry");
  assert.equal(over.cards()[0]!.failures, 1);

  const at = setup(t, discord((call) => (call.path === `/channels/${CHANNEL}` ? new Response(sized(unknown, 4 * KIB), { status: 404 }) : undefined)));
  await at.ended();
  await at.fire();
  assert.deepEqual(at.cards(), [], "a whole 404 at the limit still retires the card");
});

test("an oversized 404 stream is cancelled shortly past 4 KiB", async (t) => {
  const stream = metered(256 * MIB, 4 * KIB);
  const { reason } = await failedReason(t, discord((call) => (call.path === `/channels/${CHANNEL}` ? new Response(stream.body, { status: 404 }) : undefined)));
  assert.equal(reason, "channel_404");
  assert.ok(stream.seen.pulled <= 16 * KIB, `pulled ${stream.seen.pulled} bytes`);
});

// Discord-shaped worst realistic page: Nitro-length multibyte replies that each carry their referenced message.
const reply = (index: number, content = "你".repeat(4000)) => ({
  id: sf(100 + index), channel_id: CHANNEL, author: { id: "500000000000000001" }, content,
  referenced_message: { id: sf(index), channel_id: CHANNEL, author: { id: "500000000000000002" }, content },
});
const bytes = (value: unknown) => new TextEncoder().encode(JSON.stringify(value)).byteLength;
// A 100-message page of exactly `size` bytes, padded in its last message.
const pageOf = (size: number, first: unknown[] = []) => {
  const page = [...first, ...Array.from({ length: 100 - first.length }, (_, index) => reply(index + 1, "x"))];
  page[99] = { ...(page[99] as object), content: "x".repeat(size - bytes(page) + 1) };
  assert.equal(bytes(page), size);
  return page;
};

test("a legitimate history page of several MiB is read and its card deleted", async (t) => {
  const page = [...Array.from({ length: 49 }, (_, index) => reply(index + 1)), card(sf(7), BOT, MARKER),
    ...Array.from({ length: 50 }, (_, index) => reply(index + 50))];
  assert.ok(bytes(page) > 2 * MIB && bytes(page) < 4 * MIB, `the fixture is ${bytes(page)} bytes`);
  const { calls, fire, cards, ended } = setup(t, discord((call) => (history(call) ? Response.json(page) : undefined)));
  await ended();
  await fire();
  assert.deepEqual(deletes(calls), [sf(7)]);
  assert.equal(cards()[0]!.failures, 0);
});

test("a history page is read at exactly 8 MiB and refused as history_size one byte past", async (t) => {
  const at = pageOf(8 * MIB, [card(sf(7), BOT, MARKER)]);
  const ok = setup(t, discord((call) => (history(call) ? new Response(JSON.stringify(at)) : undefined)));
  await ok.ended();
  await ok.fire();
  assert.deepEqual(deletes(ok.calls), [sf(7)]);

  const over = await failedReason(t, discord((call) => (history(call) ? new Response(JSON.stringify(pageOf(8 * MIB + 1))) : undefined)));
  assert.equal(over.reason, "history_size");
  assert.deepEqual(deletes(over.calls), []);
});

test("a history page past 8 MiB is cancelled shortly past the cap", async (t) => {
  const stream = metered(256 * MIB);
  const { reason } = await failedReason(t, discord((call) => (history(call) ? new Response(stream.body) : undefined)));
  assert.equal(reason, "history_size");
  assert.ok(stream.seen.pulled > 8 * MIB && stream.seen.pulled <= 8 * MIB + 256 * KIB, `pulled ${stream.seen.pulled} bytes`);
});

const MARKERS = ["a", "b", "c", "d", "e"].map((letter) => letter.repeat(20));
/** Chatter takes even offsets, so one copy per marker lands between messages on every page. */
const COPY = (index: number) => sf(1041 + index * 90);
/** Discord's `after` paging over one channel: the oldest 100 messages past the boundary, newest first. */
const paged = (messages: { id: string }[]) => (call: Call) => {
  const after = BigInt(new URLSearchParams(call.path.split("?")[1]).get("after")!);
  return Response.json(messages.filter(({ id }) => BigInt(id) > after)
    .sort((a, b) => Number(BigInt(a.id) - BigInt(b.id))).slice(0, 100).reverse());
};
const chatter = (count: number, from = 1000) => Array.from({ length: count }, (_, index) =>
  ({ id: sf(from + index * 2), channel_id: CHANNEL, author: { id: "500000000000000001" }, components: [] }));
const permissionReads = (calls: Call[]) => calls.filter((call) => call.method === "GET"
  && [`/channels/${CHANNEL}`, `/guilds/${GUILD}`, `/guilds/${GUILD}/members/${BOT}`].includes(call.path));

/** Ends one card per marker, each started a second after the last, over two leases of one identity. */
async function endFive({ music, time }: ReturnType<typeof setup>) {
  for (const [epoch, markers] of [[1, MARKERS.slice(0, 3)], [2, MARKERS.slice(3)]] as const) {
    await music.lease(GUILD, CHANNEL);
    for (const marker of markers) {
      assert.equal(await music.cardBegin(1, epoch, marker), true);
      await music.cardSettled(1, epoch, marker, null);
      time.now += 1000;
    }
    await music.release(1, epoch);
  }
}

test("five records over one three-page history read each page once per pass, and each retires on two proven passes", async (t) => {
  const messages = [...chatter(230), ...MARKERS.map((marker, index) => card(COPY(index), BOT, marker))];
  const run = setup(t, discord((call) => {
    if (call.method === "DELETE") messages.splice(messages.findIndex(({ id }) => call.path.endsWith(id)), 1);
    else if (history(call)) return paged(messages)(call);
  }));
  const { calls, cards, fire, state, time, drain } = run;
  await endFive(run);
  for (let wake = 0; wake < 3; wake++) await fire();
  assert.deepEqual(deletes(calls).sort(), MARKERS.map((_, index) => COPY(index)).sort());
  assert.equal(cards().length, 5, "one pass is not proof");
  assert.equal(state.alarm, time.now + MINUTE);
  const reads = () => [calls.filter(history).length, permissionReads(calls).length];
  const first = reads();
  await drain();
  assert.deepEqual(cards(), []);
  t.diagnostic(`history and permission reads: pass one ${first}, both passes ${reads()}`);
  assert.deepEqual([first, reads()], [[3, 6], [6, 12]]);
});

test("a shared last page retires no record when history is unreadable after it", async (t) => {
  const overwrites: unknown[] = [];
  const run = setup(t, discord((call) => {
    if (!history(call)) return undefined;
    overwrites.splice(0, 1, { id: GUILD, type: 0, allow: "0", deny: READABLE });
    return Response.json([]);
  }, overwrites));
  await endFive(run);
  for (let pass = 0; pass < 3; pass++) {
    overwrites.length = 0;
    run.time.now = Math.max(run.time.now, run.state.alarm!);
    await run.fire();
  }
  assert.deepEqual(run.cards().map((row) => row.failures), [3, 3, 3, 3, 3]);
});

test("a record starting its pass makes its own permission check before it counts a page another record read", async (t) => {
  const messages = chatter(100, 1);
  const overwrites: unknown[] = [];
  const run = setup(t, discord((call) => (history(call) ? paged(messages)(call) : undefined), overwrites));
  const { music, time, fire, calls, cards, ended } = run;
  await ended(null);
  time.now += 10 * MINUTE;
  await fire();
  assert.equal(cards()[0]!.cursor, sf(199));
  await music.lease(GUILD, CHANNEL);
  await music.cardBegin(1, 2, NEWER);
  await music.cardSettled(1, 2, NEWER, null);
  await music.release(1, 2);
  // The first record's next page is full and also covers the newcomer's start, but access is denied by then.
  const recent = Number((BigInt(time.now - MINUTE / 2) - 1_800_000_000_000n) << 22n);
  messages.push(...chatter(150, recent));
  overwrites.push({ id: GUILD, type: 0, allow: "0", deny: READABLE });
  await fire();
  assert.equal(calls.filter(history).length, 2);
  assert.deepEqual(cards().map((row) => [row.marker, row.failures]), [[MARKER, 0], [NEWER, 1]]);
});

test("an ambiguous create sharing pages with settled records still waits out its settle window", async (t) => {
  const messages: { id: string }[] = chatter(3);
  const run = setup(t, discord((call) => (history(call) ? paged(messages)(call) : undefined)));
  const { music, time, state, fire, calls, cards } = run;
  const started = time.now;
  await music.lease(GUILD, CHANNEL);
  await music.cardBegin(1, 1, MARKER);
  await music.cardBegin(1, 1, NEWER);
  await music.cardSettled(1, 1, NEWER, null);
  await music.release(1, 1);
  await fire();
  time.now = state.alarm!;
  await fire();
  assert.deepEqual(cards().map((row) => [row.marker, row.state]), [[MARKER, "unresolved"]]);
  messages.push(card(sf(5000), BOT, MARKER));
  time.now = started + SETTLED_MS;
  await fire();
  assert.deepEqual(deletes(calls), [sf(5000)]);
  assert.equal(cards().length, 1);
  time.now += MINUTE;
  await fire();
  assert.deepEqual(cards(), []);
});

test("a 429 on a shared page is one request, and every waiting record keeps Retry-After", async (t) => {
  let limited = true;
  const run = setup(t, discord((call) => {
    if (!history(call)) return undefined;
    return limited ? new Response(null, { status: 429, headers: { "retry-after": "600" } }) : paged(chatter(3))(call);
  }));
  const { calls, cards, fire, time, drain } = run;
  await endFive(run);
  await fire();
  assert.equal(calls.filter(history).length, 1);
  assert.deepEqual(cards().map((row) => row.failures).sort(), [0, 0, 0, 0, 1]);
  assert.deepEqual(new Set(cards().map((row) => row.due)), new Set([time.now + 10 * MINUTE]));
  limited = false;
  await drain();
  assert.deepEqual(cards(), []);
});

test("a page is shared only within its own channel", async (t) => {
  const OTHER = "200000000000000002";
  const run = setup(t, (call) => {
    const channel = /^\/channels\/(\d+)\/messages\?/.exec(call.path)?.[1];
    if (channel) return Response.json([card(sf(channel === CHANNEL ? 1 : 2), BOT, channel === CHANNEL ? MARKER : NEWER, channel)]);
    if (call.path === `/channels/${OTHER}`) return Response.json({ guild_id: GUILD, permission_overwrites: [] });
    return discord(() => undefined)(call);
  });
  const { music, calls, fire, ended } = run;
  await ended(null);
  await music.lease(GUILD, OTHER);
  await music.cardBegin(1, 2, NEWER);
  await music.cardSettled(1, 2, NEWER, null);
  await music.release(1, 2);
  await fire();
  assert.deepEqual(calls.filter((call) => call.method === "DELETE").map((call) => call.path).sort(),
    [`/channels/${CHANNEL}/messages/${sf(1)}`, `/channels/${OTHER}/messages/${sf(2)}`]);
});

test("a record a full page does not reach reads on from its own position", async (t) => {
  const messages: { id: string }[] = chatter(230);
  const run = setup(t, discord((call) => (history(call) ? paged(messages)(call) : undefined)));
  const { music, time, fire, calls, ended } = run;
  await ended(null);
  time.now += 10 * MINUTE;
  await music.lease(GUILD, CHANNEL);
  await music.cardBegin(1, 2, NEWER);
  await music.cardSettled(1, 2, NEWER, null);
  await music.release(1, 2);
  const copy = String(((BigInt(time.now) - 1_420_070_400_000n) << 22n) + 1n);
  messages.push(card(copy, BOT, NEWER));
  await fire();
  assert.equal(calls.filter(history).length, 2);
  assert.deepEqual(deletes(calls), [copy]);
});

const denied = () => Response.json({ guild_id: GUILD, permission_overwrites: [{ id: GUILD, type: 0, allow: "0", deny: READABLE }] });
for (const { closing, answer, retiredByAnswer } of [
  { closing: "finds history unreadable", answer: denied, retiredByAnswer: 0 },
  { closing: "gets a 500", answer: () => new Response(null, { status: 500 }), retiredByAnswer: 0 },
  { closing: "loses its connection", answer: () => { throw new TypeError("fetch failed"); }, retiredByAnswer: 0 },
  { closing: "gets a malformed channel", answer: () => Response.json({ guild_id: GUILD }), retiredByAnswer: 0 },
  // Unknown Channel retires the record that asked. By the second pass every other card is already deleted.
  { closing: "gets Unknown Channel", answer: () => missing(10003), retiredByAnswer: 1 },
]) {
  test(`a page whose closing check ${closing} is proof for no other record`, async (t) => {
    const messages = MARKERS.map((marker, index) => card(COPY(index), BOT, marker));
    let armed = false, hidden = false;
    const run = setup(t, discord((call) => {
      if (call.method === "DELETE") messages.splice(messages.findIndex(({ id }) => call.path.endsWith(id)), 1);
      else if (history(call)) {
        if (!armed) return paged(messages)(call);
        // Access is lost as this page is read and is back right after the next permission check.
        armed = false, hidden = true;
        return Response.json([]);
      } else if (call.path === `/channels/${CHANNEL}` && hidden) {
        hidden = false;
        return answer();
      }
    }));
    await endFive(run);
    for (let pass = 0; pass < 2; pass++) {
      armed = true;
      run.time.now = Math.max(run.time.now, run.state.alarm!);
      await run.fire();
    }
    armed = false;
    await run.drain(20);
    t.diagnostic(`cards left: ${messages.length}`);
    assert.equal(messages.length, retiredByAnswer, "cards left in the channel with no record");
    assert.deepEqual(run.cards(), []);
  });
}

for (const count of [0, 230]) {
  test(`access lost only while the last page is read, in both passes, costs no neighbour its card (${count} other messages)`, async (t) => {
    const messages = [...chatter(count), ...MARKERS.map((marker, index) => card(sf(5000 + index), BOT, marker))];
    const lost = new Set<number>();
    const run = setup(t, discord((call) => {
      if (call.method === "DELETE") messages.splice(messages.findIndex(({ id }) => call.path.endsWith(id)), 1);
      else if (history(call)) {
        const after = BigInt(new URLSearchParams(call.path.split("?")[1]).get("after")!);
        const tail = messages.filter(({ id }) => BigInt(id) > after).length < 100;
        // Discord answers an unreadable history with an empty page. Both permission checks around it pass.
        if (tail && lost.size < 2 && !lost.has(run.time.now)) return lost.add(run.time.now), Response.json([]);
        return paged(messages)(call);
      }
    }));
    await endFive(run);
    await run.drain(40);
    const left = messages.filter(({ id }) => BigInt(id) >= BigInt(sf(5000))).length;
    t.diagnostic(`cards left: ${left}`);
    assert.equal(lost.size, 2);
    assert.ok(left <= 1, `${left} cards left in the channel with no record`);
    assert.deepEqual(run.cards(), []);
  });
}

/** An ended card with a queue to restore, in a channel whose deletes Discord answers with `deletion`. */
async function endedCard(t: TestContext, deletion: number, answer: (run: { music: GuildMusic }) => Promise<number>,
  extra: Record<string, unknown> = {}) {
  const USER = "500000000000000001", SONG = "10000000-0000-4000-8000-000000000001";
  const start = String((1n << 10n) | (1n << 16n) | (1n << 20n) | (1n << 31n));
  const started: string[] = [];
  const lookup = { ms: 0 };
  const run = setup(t, discord(({ method, path }) => {
    if (path === `/guilds/${GUILD}/voice-states/${USER}`) {
      run.time.now += lookup.ms;
      return Response.json({ user_id: USER, channel_id: CHANNEL });
    }
    if (path === `/guilds/${GUILD}`) return Response.json({ owner_id: OTHER_BOT, roles: [{ id: GUILD, permissions: start }] });
    if (path === `/guilds/${GUILD}/members/${USER}`) return Response.json({ roles: [] });
    if (method === "POST" && path === `/channels/${CHANNEL}/messages`) return Response.json({ code: 50013 }, { status: 403 });
    if (path === `/channels/${CHANNEL}/messages/${ID}`) {
      return method === "DELETE" ? new Response(null, { status: deletion }) : Response.json(card(ID, BOT, MARKER));
    }
    if (path.startsWith(`/channels/${CHANNEL}/messages?`)) return Response.json([]);
  }), undefined, {
    NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_API_KEY: "ntk_fixture", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com",
    MUSIC_BOT: { getByName: () => ({
      enqueue: async () => (started.push("restore"), answer(run)), join: async () => (started.push("join"), answer(run)),
    }) },
    ...extra,
  });
  const { music, time } = run;
  await music.lease(GUILD, CHANNEL);
  await music.cardBegin(1, 1, MARKER);
  await music.cardSettled(1, 1, MARKER, ID);
  const body = { components: [{ type: 2, custom_id: `twm:${MARKER}:4:restore` }] };
  assert.equal((await music.publishCard(1, 1, { marker: MARKER, create: false, body, fallback: null, restore: [[SONG, 1000]] })).status, 204);
  await music.release(1, 1);
  let presses = 0;
  const press = (action: string) => music.press({ id: String(++presses), until: time.now + MINUTE, identity: 1, guild: GUILD,
    channel: CHANNEL, message: ID, user: USER, roles: [], permissions: String(1n << 5n), customId: `twm:${MARKER}:4:${action}` });
  return { ...run, started, lookup, press };
}

test("an ended card's buttons stop at ten minutes even while Discord refuses to delete it", async (t) => {
  const { time, fire, press, started, calls, music } = await endedCard(t, 500, async () => 503);
  const ended = time.now;
  time.now = ended + ENDED_CARD_MS - 1;
  assert.match(String(await press("restore")), /Try again/);
  assert.deepEqual(started.splice(0), ["restore"], "a failed press keeps the buttons until then");
  time.now = ended + ENDED_CARD_MS;
  await fire();
  assert.deepEqual(deletes(calls), [ID]);
  for (const action of ["restore", "autoplay", "join"]) assert.equal(await press(action), ENDED, action);
  assert.deepEqual(started, []);
  assert.equal((await music.settings()).autoplay_mode, "off");
});

test("an ended card whose ten minutes run out during the voice lookup starts nothing", async (t) => {
  const { time, press, started, lookup } = await endedCard(t, 204, async () => 204);
  time.now += ENDED_CARD_MS - 1;
  lookup.ms = 1;
  assert.equal(await press("restore"), ENDED);
  assert.deepEqual(started, []);
});

test("Restore reports expiry when recovery finds an empty channel at ten minutes", async (t) => {
  const { music, time, press, started } = await endedCard(t, 500, async () => 204, {
    MUSIC_CONTROL_HMAC: "11".repeat(32),
    TWO_BOT: { fetch: async () => {
      time.now += 1000;
      return Response.json({ presence: "empty" });
    } },
  });
  time.now += ENDED_CARD_MS - 1000;
  await music.lease(GUILD, CHANNEL);
  await music.saveResume(1, 2, JSON.stringify({ queue: { current: { recording_mbid: "interrupted" } } }));
  await music.interruptResume(1, 2);
  await music.release(1, 2);
  assert.equal(await press("restore"), ENDED);
  assert.deepEqual(started, []);
});

test("Restore can retry when Discord refuses the replacement card", async (t) => {
  let status: number | undefined;
  const { press, fire, calls } = await endedCard(t, 204, async ({ music }) => {
    if (status !== undefined) return 204;
    status = (await music.publishCard(1, 2, { marker: NEWER, create: true, body: card(sf(1), BOT, NEWER), fallback: null })).status;
    return 503;
  });
  assert.match(String(await press("restore")), /Try again/);
  assert.equal(status, 403);
  await fire();
  assert.deepEqual(deletes(calls), []);
  assert.deepEqual(await press("restore"), { message: `Restored 1 song in <#${CHANNEL}>.` });
  assert.equal(await press("restore"), ENDED);
});

for (const [deletion, outcome] of [[204, "is deleted"], [500, "stays refused while Discord keeps it"]] as const) {
  test(`an ended card whose Join fails after a new card was delivered ${outcome}`, async (t) => {
    const { fire, press, started, calls, cards } = await endedCard(t, deletion, async ({ music }) => {
      assert.equal(await music.cardBegin(1, 2, NEWER), true);
      await music.cardSettled(1, 2, NEWER, sf(1));
      return 503;
    });
    assert.match(String(await press("join")), /Try again/);
    assert.deepEqual(started.splice(0), ["join"]);
    for (const action of ["restore", "autoplay", "join"]) assert.equal(await press(action), ENDED, action);
    assert.deepEqual(started, [], "the new player is left alone");
    await fire();
    assert.deepEqual(deletes(calls), [ID], "the old card goes at once, not after its ten minutes");
    assert.ok(cards().some(({ marker }) => marker === NEWER));
  });
}

test("an ended card whose Join failed still goes when a new card begins", async (t) => {
  const { music, press } = await endedCard(t, 204, async () => 503);
  assert.match(String(await press("join")), /Try again/);
  assert.equal(await music.cardBegin(1, 2, NEWER), true);
  assert.equal(await press("restore"), ENDED);
});

test("a Restore that fails after a new card was delivered keeps its songs for the next press", async (t) => {
  let fails = true;
  const { fire, press, calls } = await endedCard(t, 204, async ({ music }) => {
    if (!fails) return 204;
    fails = false;
    assert.equal(await music.cardBegin(1, 2, NEWER), true);
    await music.cardSettled(1, 2, NEWER, sf(1));
    return 503;
  });
  assert.match(String(await press("restore")), /Try again/);
  await fire();
  assert.deepEqual(deletes(calls), []);
  assert.deepEqual(await press("restore"), { message: `Restored 1 song in <#${CHANNEL}>.` });
  await fire();
  assert.deepEqual(deletes(calls), [ID]);
});

test("an empty last page is read by each record, never more often than without sharing", async (t) => {
  for (const [count, reads] of [
    [0, [10, 60]], // quiet: five records, two passes, one page each
    [200, [14, 36]], // two shared full pages, then an empty one each
    [201, [6, 12]], // one message more, and the last page is shared too
  ] as const) {
    const messages = chatter(count);
    const run = setup(t, discord((call) => (history(call) ? paged(messages)(call) : undefined)));
    await endFive(run);
    await run.drain(40);
    const actual = [run.calls.filter(history).length, permissionReads(run.calls).length];
    t.diagnostic(`${count} messages: history and permission reads ${actual}`);
    assert.deepEqual(actual, reads);
    assert.deepEqual(run.cards(), []);
  }
});
