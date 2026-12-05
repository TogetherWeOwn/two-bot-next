import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { TwoBotContainer } from "../src/index.ts";
import { callbackRequest } from "../src/music/control.ts";
import { Catalogue } from "../src/music/index.ts";
import { notifyOps, OPS_ALERT_WINDOWS, type OpsAlertEvent } from "../src/music/ops-alert.ts";

const HMAC = "ab".repeat(32); // a fixture key, not a credential
const GUILD = "100000000000000001";
const OTHER_GUILD = "100000000000000002";
const CHANNEL = "300000000000000001";
const HOUR = 60 * 60 * 1000;
const EVENTS = Object.keys(OPS_ALERT_WINDOWS) as OpsAlertEvent[];

async function signed(payload: object, key = HMAC) {
  const request = await callbackRequest(key, "ops-alert", payload, AbortSignal.timeout(5_000));
  request!.headers.set("x-two-music-deadline", String(Date.now() + 10_000));
  return request!;
}

/** The main Worker's Durable Object with fake storage, a recorded Discord and a controllable clock. */
function mainBot(t: TestContext, env: Record<string, unknown> = {}) {
  const time = { now: 1_800_000_000_000 };
  t.mock.method(Date, "now", () => time.now);
  const posts: { url: string; body: { content: string; allowed_mentions: unknown }; auth: string | null }[] = [];
  const discord = { status: 200 };
  t.mock.method(globalThis, "fetch", async (url: URL, init: RequestInit) => {
    posts.push({ url: String(url), body: JSON.parse(String(init.body)), auth: new Headers(init.headers).get("authorization") });
    return new Response(null, { status: discord.status });
  });
  const stored = new Map<string, unknown>();
  const storage = {
    get: async (key: string) => stored.get(key),
    put: async (key: string, value: unknown) => void stored.set(key, value),
    delete: async (key: string) => stored.delete(key),
  };
  const bot = Object.assign(Object.create(TwoBotContainer.prototype), {
    env: {
      TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL_HMAC: HMAC, MUSIC_CONTROL: { fetch: () => {} },
      OPS_ALERT_FORWARDING: "on", OPS_ALERT_CHANNEL_ID: CHANNEL, DISCORD_TOKEN: "bot-token", ...env,
    },
    ctx: { storage }, id: () => "d", lastRelease: null,
    ownership: { require: async () => {} }, owned: async (operation: () => Promise<Response>) => operation(),
  }) as { musicCallback(request: Request): Promise<Response> };
  const report = async (payload: object = { event: EVENTS[0], guild: GUILD }) => (await bot.musicCallback(await signed(payload))).status;
  return { report, posts, discord, time, stored, bot };
}

test("each event posts one fixed ops message per guild and dedupe window", async (t) => {
  const { report, posts, time } = mainBot(t);
  for (const event of EVENTS) {
    const window = OPS_ALERT_WINDOWS[event];
    const before = posts.length;
    assert.equal(await report({ event, guild: GUILD }), 204);
    assert.equal(await report({ event, guild: GUILD }), 204);
    time.now += window - 1;
    assert.equal(await report({ event, guild: GUILD }), 204);
    assert.equal(posts.length, before + 1, event);
    assert.equal(await report({ event, guild: OTHER_GUILD }), 204); // another guild has its own window
    time.now += 1;
    assert.equal(await report({ event, guild: GUILD }), 204);
    assert.equal(posts.length, before + 3, event);
  }
  const [first] = posts;
  assert.equal(first!.url, `https://discord.com/api/v10/channels/${CHANNEL}/messages`);
  assert.equal(first!.auth, "Bot bot-token");
  assert.deepEqual(first!.body, {
    content: `TWO Music alert: ${EVENTS[0]} (guild ${GUILD})`, allowed_mentions: { parse: [], replied_user: false },
  });
  // The text is fixed: only the event name and guild ID can differ.
  for (const post of posts) assert.match(post.body.content, /^TWO Music alert: music_[a-z_]+ \(guild \d{18}\)$/);
  assert.equal(OPS_ALERT_WINDOWS.music_card_cleanup_exhausted > OPS_ALERT_WINDOWS.music_catalogue_stale, true);
});

test("forwarding off, or without a channel or token, sends and records nothing", async (t) => {
  for (const env of [{ OPS_ALERT_FORWARDING: "off" }, { OPS_ALERT_FORWARDING: undefined }, { OPS_ALERT_CHANNEL_ID: undefined }, { DISCORD_TOKEN: "" }]) {
    const { report, posts, stored } = mainBot(t, env);
    for (const event of EVENTS) assert.equal(await report({ event, guild: GUILD }), 204);
    assert.deepEqual([posts.length, stored.size], [0, 0]);
  }
});

test("a Discord failure answers 503, logs a fixed event and lets the next report retry", async (t) => {
  const { report, posts, discord, stored } = mainBot(t);
  const warnings: string[] = [];
  t.mock.method(console, "warn", (line: unknown) => warnings.push(String(line)));
  discord.status = 500;
  assert.equal(await report(), 503);
  assert.equal(stored.size, 0);
  discord.status = 200;
  assert.equal(await report(), 204);
  assert.equal(posts.length, 2);
  assert.equal(JSON.parse(warnings[0]!).event, "music_ops_alert_webhook_failed");
  assert.equal(JSON.parse(warnings[0]!).status, 500);
  assert.doesNotMatch(warnings.join("\n"), /bot-token/);
});

test("only a correctly signed alert for a known event and guild is posted", async (t) => {
  const { report, bot, posts } = mainBot(t);
  const event = EVENTS[0]!;
  for (const payload of [
    {}, { event }, { guild: GUILD }, { event: "container_unready_alert", guild: GUILD }, { event: "__proto__", guild: GUILD },
    { event, guild: "not-a-guild" }, { event, guild: 100000000000000001 }, { event, guild: GUILD, user: "889902336000000077" },
    [event, GUILD],
  ]) assert.equal(await report(payload), 400, JSON.stringify(payload));
  assert.equal(await report({ event, guild: GUILD }), 204);
  // A key other than two-bot's, and a tampered body, are refused before anything is read.
  const forged = await signed({ event, guild: OTHER_GUILD }, "cd".repeat(32));
  assert.equal((await bot.musicCallback(forged)).status, 400);
  const original = await signed({ event, guild: OTHER_GUILD });
  const tampered = new Request(original, { body: JSON.stringify({ event, guild: GUILD }) });
  assert.equal((await bot.musicCallback(tampered)).status, 400);
  assert.equal(posts.length, 1);
});

test("music sends only the event name and guild ID, and never throws on a refused alert", async (t) => {
  const seen: Request[] = [];
  const warnings: string[] = [];
  t.mock.method(console, "warn", (line: unknown) => warnings.push(String(line)));
  const target = (respond: () => Promise<Response>) => ({ fetch: async (request: Request) => { seen.push(request); return respond(); } }) as unknown as Fetcher;
  const env = (TWO_BOT?: Fetcher, MUSIC_GUILD_ID = GUILD) => ({ TWO_BOT, MUSIC_CONTROL_HMAC: HMAC, MUSIC_GUILD_ID });
  assert.equal(await notifyOps(env(target(async () => new Response(null, { status: 204 }))), "music_catalogue_stale"), true);
  assert.equal(seen[0]!.url, "https://two-bot.internal/internal/music/ops-alert");
  assert.deepEqual(await seen[0]!.json(), { event: "music_catalogue_stale", guild: GUILD });
  assert.deepEqual(warnings, []);
  for (const refused of [
    target(async () => new Response(null, { status: 503 })), target(async () => new Response(null, { status: 404 })),
    target(async () => { throw Error("member 889902336000000077 token xyz"); }),
  ]) assert.equal(await notifyOps(env(refused), "music_card_cleanup_exhausted"), false);
  await notifyOps({ MUSIC_CONTROL_HMAC: "not-a-key", MUSIC_GUILD_ID: GUILD, TWO_BOT: target(async () => new Response(null, { status: 204 })) }, "music_catalogue_stale");
  assert.equal(warnings.length, 4);
  for (const line of warnings) assert.match(line, /^\{"event":"music_ops_alert_undelivered","alert":"music_[a-z_]+"\}$/);
  // No binding or no valid guild: nothing is sent and nothing is logged.
  const calls = seen.length;
  assert.equal(await notifyOps(env(undefined), "music_catalogue_stale"), true);
  assert.equal(await notifyOps(env(target(async () => new Response(null, { status: 204 })), ""), "music_catalogue_stale"), true);
  assert.equal(seen.length, calls);
  assert.equal(warnings.length, 4);
});

function catalogue(t: TestContext, twoBot: Fetcher) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const time = { now: 1_800_000_000_000 };
  t.mock.method(Date, "now", () => time.now);
  t.mock.method(console, "warn", () => {});
  const storage = {
    sql: { exec: (query: string, ...args: (string | number | null)[]) => {
      if (!args.length && query.includes(";")) { db.exec(query); return { toArray: () => [], one: () => undefined }; }
      const rows = db.prepare(query).all(...args);
      return { toArray: () => rows, one: () => rows[0] };
    } },
    setAlarm: async () => {},
  };
  const env = { TWO_BOT: twoBot, MUSIC_CONTROL_HMAC: HMAC, MUSIC_GUILD_ID: GUILD }; // no NNTune settings: every refresh fails
  return { object: new Catalogue({ storage } as unknown as DurableObjectState, env as never), time, db };
}

test("a stale catalogue reports once per six hours, after the failed refresh is recorded", async (t) => {
  const calls: unknown[] = [];
  let state: unknown;
  const holder: { db?: DatabaseSync } = {};
  const twoBot = { fetch: async (request: Request) => {
    state = { ...holder.db!.prepare("SELECT cursor, alerted FROM state").get() };
    calls.push(await request.json());
    throw Error("two-bot is unreachable");
  } } as unknown as Fetcher;
  const { object, time, db } = catalogue(t, twoBot);
  holder.db = db;
  await object.alarm();
  assert.deepEqual(calls, [{ event: "music_catalogue_stale", guild: GUILD }]);
  assert.deepEqual(state, { cursor: null, alerted: time.now }); // already written when the alert left
  await object.alarm();
  time.now += 6 * HOUR - 1;
  await object.alarm();
  assert.equal(calls.length, 1);
  time.now += 1;
  await object.alarm(); // a refused alert never stopped the refresh from retrying
  assert.equal(calls.length, 2);
});
