import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { MUSIC_HOST } from "../src/music-bridge.ts";
import { MusicBot } from "../src/music/bot.ts";
import { sendCard, type CardUpdate } from "../src/music/card.ts";
import emojis from "../src/music/emojis.json" with { type: "json" };
import { discordAnswer } from "./fixtures/music-discord.ts";

const GUILD = "100000000000000001";
const A = "200000000000000001";
const KEY = "ab".repeat(16);
const APP = "400000000000000001";
const OTHER_APP = "400000000000000002";
const MARKER = "abcdefghij0123456789";
const SESSION = { guild: GUILD, channel: A, identity: 1, epoch: 3, key: KEY, phase: "running" };

function bot(session?: object, running = true, fence?: number, renewed = (epoch: number) => epoch === 3) {
  const values = new Map<string, unknown>(Object.entries({ session, fence }).filter(([, value]) => value !== undefined));
  const calls: string[] = [];
  const runtime = { running };
  const env = { MUSIC_BOT_TOKEN_1: "token-1", MUSIC_BOT_TOKEN_2: "token-2", GUILD_MUSIC: { getByName: (name: string) => ({
    settings: async () => ({ accent: "cover", small_art: true }),
    renew: async (identity: number, epoch: number) => (calls.push(`renew ${name} ${identity} ${epoch}`), renewed(epoch)),
    release: async (identity: number, epoch: number) => { calls.push(`release ${name} ${identity} ${epoch}`); },
    interruptResume: async () => {},
  }) } };
  const put = async (key: string | Record<string, unknown>, value?: unknown) => {
    for (const [k, v] of Object.entries(typeof key === "string" ? { [key]: value } : key)) values.set(k, v);
  };
  const storage = { get: async (key: string) => values.get(key), put, delete: async (key: string) => values.delete(key) };
  const instance = Object.assign(Object.create(MusicBot.prototype), {
    stopped: 0,
    env, ctx: { container: runtime, storage },
    destroy: async () => { calls.push("destroy"); runtime.running = false; },
    renewActivityTimeout: () => calls.push("activity"),
    startAndWaitForPorts: async (options: unknown) => { calls.push(JSON.stringify(options)); runtime.running = true; },
  }) as MusicBot;
  return { instance, calls, values, runtime, storage };
}

test("heartbeats need the current epoch and launch key; only the current launch can be stopped", async () => {
  const live = bot(SESSION);
  assert.equal(await live.instance.heartbeat(3, KEY), true);
  assert.deepEqual(live.calls, [`renew ${GUILD} 1 3`, "activity"]);
  const other = bot(SESSION);
  assert.equal(await other.instance.heartbeat(2, KEY), false);
  assert.equal(await other.instance.heartbeat(3, "f".repeat(32)), false);
  assert.deepEqual(other.calls, []);
  const expired = bot({ ...SESSION, epoch: 4 });
  assert.equal(await expired.instance.heartbeat(4, KEY), false);
  assert.deepEqual(expired.calls, [`renew ${GUILD} 1 4`, "destroy"]);

  const replaced = bot({ ...SESSION, epoch: 4 }, true, 4, () => false);
  replaced.instance.env.GUILD_MUSIC.getByName = () => ({
    renew: async () => (replaced.values.set("session", { ...SESSION, epoch: 5, key: "a".repeat(32) }), false),
  }) as never;
  assert.equal(await replaced.instance.heartbeat(4, KEY), false);
  assert.equal(replaced.runtime.running, true);
  const late = bot(SESSION);
  late.instance.env.GUILD_MUSIC.getByName = () => ({
    renew: async () => (late.values.set("session", { ...SESSION, epoch: 4, key: "a".repeat(32) }), true),
  }) as never;
  assert.equal(await late.instance.heartbeat(3, KEY), true);
  assert.deepEqual(late.calls, []);
  const starting = bot({ ...SESSION, phase: "starting" });
  assert.equal(await starting.instance.heartbeat(3, KEY), false);
  assert.deepEqual([starting.calls, starting.runtime.running], [[], true]);

  const handler = MusicBot.outboundByHost![MUSIC_HOST]!;
  const beats: unknown[] = [];
  const env = { MUSIC_BOT: { idFromString: (id: string) => id, get: (id: string) => ({
    heartbeat: async (epoch: number, key: string) => (assert.equal(id, "container-1"), beats.push([epoch, key]), true),
  }) } };
  const beat = (epoch: string, key = KEY) => handler(new Request("http://music.internal/heartbeat", {
    method: "POST", headers: { "x-music-epoch": epoch, "x-music-session": key },
  }), env, { containerId: "container-1", className: "MusicBot", params: undefined });
  for (const epoch of ["", "0", "1e3", "-1", "99999999999999999"]) assert.equal((await beat(epoch)).status, 400);
  assert.equal((await beat("3", "KEY")).status, 400);
  assert.equal((await beat("3")).status, 204);
  assert.deepEqual([beats, Object.keys(MusicBot.outboundByHost!)], [[[3, KEY]], [MUSIC_HOST]]);
});

test("occupancy reads are scoped to the live launch and return no roster", async () => {
  const { instance, values } = bot(SESSION);
  instance.env.MUSIC_CONTROL_HMAC = "11".repeat(32);
  instance.env.GUILD_MUSIC.getByName = () => ({ settings: async () => ({
    stay_247: true, pause_when_empty: true, autoplay_mode: "radio", accent: "cover",
  }) }) as never;
  let calls = 0;
  instance.env.TWO_BOT = { fetch: async (request: Request) => {
    calls++;
    assert.equal(new URL(request.url).pathname, "/internal/music/humans-present");
    assert.match(request.headers.get("x-music-signature") ?? "", /^[0-9a-f]{64}$/);
    assert.deepEqual(await request.json(), { guild_id: GUILD, channel_id: A });
    if (calls === 2) return Response.json({ presence: "unknown" });
    if (calls === 3) values.set("session", { ...SESSION, epoch: 4 });
    return Response.json({ presence: "empty", user_ids: [] });
  } } as never;
  assert.equal((await instance.occupancy(2, KEY)).status, 409);
  assert.equal((await instance.occupancy(3, "cd".repeat(16))).status, 409);
  assert.equal(calls, 0);
  const body = { stay_247: true, pause_when_empty: true, presence: "empty" };
  assert.deepEqual(await (await instance.occupancy(3, KEY)).json(), body);
  assert.deepEqual(await (await instance.occupancy(3, KEY)).json(), { ...body, presence: "unverifiable" });
  assert.equal((await instance.occupancy(3, KEY)).status, 409);
  assert.equal(calls, 3);
});

test("concurrent enqueues share a launch and require the member to still be in voice", async (t) => {
  const { instance, runtime, calls, values } = bot(undefined, false);
  const room = { guild: GUILD, channel: A, identity: 1, epoch: 3 };
  const member = "500000000000000001";
  let channel = A;
  let replacement = false;
  let outcome = new Response(null, { status: 204 });
  const queued: unknown[] = [];
  Object.assign(runtime, { getTcpPort: () => ({ fetch: async (url: string, init: RequestInit) => {
    assert.equal(url, "http://music/control");
    assert.equal(new Headers(init.headers).get("x-music-session"), (values.get("session") as typeof SESSION).key);
    queued.push(JSON.parse(String(init.body)));
    return outcome.clone();
  } }) });
  t.mock.method(globalThis, "fetch", async (url: string) => {
    if (replacement) values.set("session", { ...SESSION, epoch: 4 });
    return discordAnswer(url, { guild: GUILD, voice: { [member]: channel } });
  });
  const recording = "10000000-0000-4000-8000-000000000001";
  const enqueue = (next = false) => instance.enqueue(room, member, recording, 1000, Date.now() + 40_000, next);
  assert.deepEqual(await Promise.all([enqueue(), enqueue()]), [204, 204]);
  assert.equal(calls.length, 1, "one container start");
  assert.deepEqual(queued, Array(2).fill({ action: "enqueue", recording_mbid: recording, duration_ms: 1000, requester: member }));
  outcome = new Response(null, { status: 200 });
  assert.equal(await enqueue(), 503, "an unmarked success does not acknowledge a duplicate");
  outcome = new Response(null, { status: 200, headers: { "x-music-enqueue-result": "already_queued" } });
  assert.equal(await enqueue(true), "already_queued");
  assert.deepEqual(queued[3], { action: "enqueue", recording_mbid: recording, duration_ms: 1000, requester: member, play_next: true });

  channel = "200000000000000002";
  assert.equal(await enqueue(), 403);
  channel = A;
  replacement = true;
  assert.equal(await enqueue(true), 409);
  assert.equal(queued.length, 4, "neither a different channel nor a replaced lease reaches the queue");
});

test("a replacement during the final Discord reads blocks dispatch even if destroy leaves the player running", async (t) => {
  const { instance, runtime, values } = bot(SESSION);
  const member = "500000000000000001";
  const pending: Promise<unknown>[] = [];
  Object.assign(instance.ctx, { waitUntil: (work: Promise<unknown>) => pending.push(work) });
  instance.destroy = async () => {};
  const send = t.mock.fn(async () => new Response(null, { status: 410 }));
  Object.assign(runtime, { getTcpPort: () => ({ fetch: send }) });
  let reads = 0;
  t.mock.method(globalThis, "fetch", async (url: string) => {
    if (String(url).endsWith(`/channels/${A}`) && ++reads === 2) {
      const save = new Request("https://music.internal/save", { method: "POST", body: JSON.stringify("replaced") });
      assert.equal((await instance.checkpoint(3, KEY, save)).status, 204);
      await Promise.all(pending);
    }
    return discordAnswer(url, { guild: GUILD, voice: { [member]: A } });
  });
  assert.equal(await instance.join(SESSION, member, Date.now() + 10_000), 409);
  assert.equal((values.get("session") as typeof SESSION).phase, "retiring");
  assert.equal(send.mock.callCount(), 0);
});

test("player controls never start the container or cross a replacement epoch during voice readback", async (t) => {
  const member = "500000000000000001";
  const room = { guild: GUILD, channel: A, identity: 1, epoch: 3 };
  const live = bot(SESSION);
  let replacement = false;
  Object.assign(live.runtime, { getTcpPort: () => ({ fetch: async (_url: string, init: RequestInit) => {
    assert.equal(new Headers(init.headers).get("x-music-session"), KEY);
    assert.deepEqual(JSON.parse(String(init.body)), { action: "move", from: 6, to: 1 });
    return new Response(null, { status: 204 });
  } }) });
  t.mock.method(globalThis, "fetch", async () => {
    if (replacement) live.values.set("session", { ...SESSION, epoch: 4 });
    return Response.json({ user_id: member, channel_id: A });
  });
  const expires = Date.now() + 5_000;
  const command = { action: "move", from: 6, to: 1 } as const;
  assert.equal((await live.instance.command(room, member, command, expires)).status, 204);
  replacement = true;
  assert.equal((await live.instance.command(room, member, command, expires)).status, 409);
  const cold = bot(undefined, false);
  assert.equal((await cold.instance.command(room, member, { action: "status" }, expires)).status, 409);
  assert.deepEqual(cold.calls, []);
});

test("remove mine forwards only the verified member to the current player", async (t) => {
  const member = "500000000000000001";
  const room = { guild: GUILD, channel: A, identity: 1, epoch: 3 };
  const live = bot(SESSION);
  const forwarded: unknown[] = [];
  Object.assign(live.runtime, { getTcpPort: () => ({ fetch: async (_url: string, init: RequestInit) => {
    assert.equal(new Headers(init.headers).get("x-music-session"), KEY);
    forwarded.push(JSON.parse(String(init.body)));
    return new Response(null, { status: 204 });
  } }) });
  let channel = A;
  let replace = false;
  t.mock.method(globalThis, "fetch", async (url: string) => {
    assert.equal(url, `https://discord.com/api/v10/guilds/${GUILD}/voice-states/${member}`);
    if (replace) live.values.set("session", { ...SESSION, epoch: 4, key: "f".repeat(32) });
    return Response.json({ user_id: member, channel_id: channel });
  });
  const invoked_at_ms = Date.now();
  const remove = () => live.instance.command(room, member, { action: "remove_mine", invoked_at_ms }, invoked_at_ms + 5_000);
  assert.equal((await remove()).status, 204);
  channel = "200000000000000002";
  assert.equal((await remove()).status, 403);
  channel = A;
  replace = true;
  assert.equal((await remove()).status, 409);
  assert.deepEqual(forwarded, [{ action: "remove_mine", requester: member, invoked_at_ms }]);
});

test("autoplay reads favorites only for live, verified listeners and stops when the switch changes", async (t) => {
  const { instance } = bot(SESSION);
  const users = Array.from({ length: 7 }, (_, index) => `50000000000000000${index}`);
  let revision: number | null = null;
  let disableDuringVoice = false;
  let overflow = false;
  let foreign = false;
  let limit = false;
  const reads: unknown[] = [];
  instance.env.MUSIC_SIMILAR_AUTOPLAY = "1";
  instance.env.GUILD_MUSIC.getByName = () => ({
    autoplayRevision: async (_id: number, _epoch: number, mode?: string) => mode === "similar" ? null : revision,
  }) as never;
  instance.env.MUSIC_CONTROL_HMAC = "cd".repeat(32);
  instance.env.TWO_BOT = { fetch: async (request: Request) => {
    assert.match(request.headers.get("x-music-signature")!, /^[0-9a-f]{64}$/);
    assert.match(request.headers.get("x-music-nonce")!, /^[0-9a-f]{32}$/);
    const body = await request.json() as { user_ids?: string[] };
    reads.push(body);
    if (request.url.endsWith("/channel-members")) return Response.json({ user_ids: users });
    if (overflow && (body.user_ids!.length > 1 || body.user_ids![0] === users[0])) return new Response(null, { status: 413 });
    return Response.json({ favorites: foreign ? [{ user_id: users[4] }] : [] });
  } } as Fetcher;
  t.mock.method(globalThis, "fetch", async (url: string, init: RequestInit) => {
    assert.equal(new Headers(init.headers).get("authorization"), "Bot token-1");
    assert.equal(init.redirect, "manual");
    const user = new URL(url).pathname.split("/").at(-1);
    const index = users.indexOf(user!);
    if (disableDuringVoice) revision = null;
    if (limit && index === 1) return new Response(null, { status: 429 });
    if (index === 6) return new Response(null, { status: 404 });
    return Response.json({ user_id: user, channel_id: index === 5 ? "moved" : A, deaf: index === 3,
      self_deaf: index === 4, mute: index === 1, self_mute: index === 2 });
  });
  const lookup = (epoch = 3, key = KEY) => instance.confirmAutoplay(epoch, key, new Request("https://music.internal/autoplay/candidates",
    { headers: { "x-music-seed": "10000000-0000-4000-8000-000000000001" } }));
  assert.equal((await lookup()).status, 409);
  revision = 1;
  assert.equal((await lookup(2)).status, 409);
  assert.equal((await lookup(3, "0".repeat(32))).status, 409);
  assert.deepEqual(reads, []);
  const result = await lookup();
  assert.equal(result.headers.get("cache-control"), "no-store");
  assert.deepEqual(await result.json(), { switch_revision: 1, favorites: [] });
  const target = { guild_id: GUILD, channel_id: A };
  assert.deepEqual(reads, [target, { guild_id: GUILD, user_ids: users.slice(0, 3) }]);
  reads.length = 0;
  overflow = true;
  assert.equal((await lookup()).status, 200);
  assert.deepEqual(reads, [target, ...[users.slice(0, 3), [users[0]], users.slice(1, 3), [users[1]], [users[2]]]
    .map((user_ids) => ({ guild_id: GUILD, user_ids }))]);
  overflow = false;
  limit = true;
  foreign = true;
  reads.length = 0;
  assert.equal((await lookup()).status, 409);
  assert.deepEqual(reads, [target, { guild_id: GUILD, user_ids: [users[0], users[2]] }]);
  disableDuringVoice = true;
  reads.length = 0;
  assert.equal((await lookup()).status, 409);
  assert.deepEqual(reads, [target]);
});

test("autoplay rechecks voice after guild admission and returns a name only on confirmed opt-in", async (t) => {
  const { instance } = bot(SESSION);
  const user = "500000000000000001";
  const calls: string[] = [];
  let channel = A;
  let voiceResponse = 200;
  let confirmationStatus = 409;
  let show_name = false;
  instance.env.GUILD_MUSIC.getByName = () => ({ admitAutoplay: async () => {
    calls.push("admit");
    return Date.now() + 5000;
  }, settleAutoplay: async () => { calls.push("settle"); } }) as never;
  instance.ctx.waitUntil = () => {};
  instance.env.MUSIC_CONTROL_HMAC = "cd".repeat(32);
  instance.env.TWO_BOT = { fetch: async (request: Request) => {
    calls.push("confirm");
    const attempt_id = request.headers.get("x-music-nonce");
    assert.equal((await request.json<{ attempt_id: string }>()).attempt_id, attempt_id);
    return Response.json({ attempt_id, show_name }, { status: confirmationStatus });
  } } as Fetcher;
  t.mock.method(globalThis, "fetch", async () => {
    calls.push("voice");
    if (voiceResponse === 0) throw Error("fixture transport failure");
    if (voiceResponse !== 200) return new Response(null, { status: voiceResponse });
    return Response.json({ user_id: user, channel_id: channel, deaf: false, self_deaf: false, member: { nick: "Name canary" } });
  });
  const pick = (attempt_id: string) => instance.confirmAutoplay(3, KEY, new Request("https://music.internal/autoplay", {
    method: "POST", body: JSON.stringify({ switch_revision: 1, confirmation: { guild_id: GUILD, user_id: user, attempt_id } }),
  }));
  channel = "moved";
  assert.equal((await pick("01".repeat(16))).status, 422);
  assert.deepEqual(calls.splice(0), ["admit", "voice", "settle"]);
  channel = A;
  for (const status of [500, 0, 429]) {
    voiceResponse = status;
    assert.equal((await pick("06".repeat(16))).status, 409);
    assert.deepEqual(calls.splice(0), ["admit", "voice"]);
  }
  voiceResponse = 200;
  assert.equal((await pick("02".repeat(16))).status, 422);
  assert.deepEqual(calls.splice(0), ["admit", "voice", "confirm", "settle"]);
  confirmationStatus = 503;
  assert.equal((await pick("03".repeat(16))).status, 409);
  assert.deepEqual(calls.splice(0), ["admit", "voice", "confirm"]);
  confirmationStatus = 200;
  assert.deepEqual(await (await pick("04".repeat(16))).json(), { attempt_id: "04".repeat(16), show_name: false });
  assert.deepEqual(calls.splice(0), ["admit", "voice", "confirm", "settle"]);
  show_name = true;
  assert.deepEqual(await (await pick("05".repeat(16))).json(), { attempt_id: "05".repeat(16), show_name: true, display_name: "Name canary" });
});

test("similar autoplay uses the private catalogue and holds admission through the actor commit", async () => {
  const { instance, runtime } = bot(SESSION);
  const recording_mbid = "10000000-0000-4000-8000-000000000001";
  const similar = { artist_mbid: "20000000-0000-4000-8000-000000000001", recordings: [recording_mbid] };
  let revision: number | null = 7;
  let lookupCount = 0;
  let held = false;
  const candidates = new Request("https://music.internal/autoplay/candidates", { headers: { "x-music-seed": recording_mbid } });
  const commit = () => new Request("https://music.internal/autoplay/similar", {
    method: "POST", body: JSON.stringify({ switch_revision: 7, queue_revision: 9, recording_mbid, duration_ms: 1000 }),
  });
  instance.env.CATALOGUE = { getByName: () => ({ similar: async (seed: string) => {
    assert.equal(seed, recording_mbid);
    lookupCount++;
    return similar;
  } }) } as never;
  instance.env.GUILD_MUSIC.getByName = () => ({
    autoplayRevision: async (_identity: number, _epoch: number, mode: string) => mode === "similar" ? revision : null,
    admitAutoplay: async (_guild: string, _identity: number, _epoch: number, supplied: number, _attempt: string, mode: string) =>
      mode === "similar" && supplied === revision ? (held = true, Date.now() + 5000) : null,
    settleAutoplay: async () => { held = false; },
  }) as never;
  Object.assign(runtime, { getTcpPort: () => ({ fetch: async (_url: string, init: RequestInit) => {
    assert.equal(held, true);
    assert.equal(new Headers(init.headers).get("x-music-session"), KEY);
    assert.ok(Number(new Headers(init.headers).get("x-music-command-expires")) > Date.now());
    assert.deepEqual(JSON.parse(String(init.body)), { action: "commit_similar", queue_revision: 9, recording_mbid, duration_ms: 1000 });
    return new Response(null, { status: 204 });
  } }) });
  assert.equal((await instance.confirmAutoplay(3, KEY, candidates)).status, 409);
  assert.equal((await instance.confirmAutoplay(3, KEY, commit())).status, 409);
  assert.equal(lookupCount, 0);
  instance.env.MUSIC_SIMILAR_AUTOPLAY = "1";
  assert.equal((await instance.confirmAutoplay(2, KEY, candidates)).status, 409);
  assert.deepEqual(await (await instance.confirmAutoplay(3, KEY, candidates)).json(), { switch_revision: 7, similar });
  revision = 8;
  assert.equal((await instance.confirmAutoplay(3, KEY, commit())).status, 409);
  revision = 7;
  assert.equal((await instance.confirmAutoplay(3, KEY, commit())).status, 204);
  assert.equal(held, false);
});

test("stops are confirmed and fenced, and only the running process's exit ends its lease", async () => {
  const running = bot(SESSION);
  assert.equal(await running.instance.stopAndConfirm(3), true);
  assert.deepEqual([running.calls, running.values.has("session"), running.values.get("fence")], [["destroy"], false, 3]);
  await assert.rejects(running.instance.launch({ ...SESSION, epoch: 3 }), /stale epoch/);
  assert.equal(await bot({ ...SESSION, epoch: 5 }).instance.stopAndConfirm(3), false);
  const stuck = bot(SESSION);
  stuck.instance.destroy = async () => {};
  assert.equal(await stuck.instance.stopAndConfirm(3), false);

  const live = bot(SESSION);
  await live.instance.onStop({ exitCode: 0, reason: "exit" });
  assert.deepEqual([live.calls, live.values.get("session")], [[], SESSION]);

  const crashed = bot(SESSION, false);
  await crashed.instance.onStop({ exitCode: 1, reason: "exit" });
  await crashed.instance.onStop({ exitCode: 1, reason: "exit" });
  assert.deepEqual(crashed.calls, [`release ${GUILD} 1 3`]);

  const fresh = bot(undefined, false, 3);
  fresh.instance.startAndWaitForPorts = async (options: unknown) => {
    await fresh.instance.onStop({ exitCode: 0, reason: "exit" });
    fresh.calls.push(JSON.stringify(options));
    fresh.runtime.running = true;
  };
  await fresh.instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 4 });
  const [options] = fresh.calls.map((call) => JSON.parse(call));
  const vars = options.startOptions.envVars;
  assert.equal(vars.MUSIC_DISCORD_TOKEN, "token-1");
  assert.ok(!JSON.stringify(options).includes("token-2"));
  assert.deepEqual(Object.keys(vars).filter((name) => name.startsWith("NNTUNE_")), []);
  assert.deepEqual(fresh.values.get("session"), { guild: GUILD, channel: A, identity: 1, epoch: 4, key: vars.MUSIC_HEARTBEAT_KEY, phase: "running" });
});

test("a launch hands its container the complete NNTune configuration", async () => {
  const nntune = {
    NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture_only", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com",
    NNTUNE_ACCESS_CLIENT_ID: "access-id.fixture", NNTUNE_ACCESS_CLIENT_SECRET: "access-secret-fixture",
  };
  const configured = bot(undefined, false, 3);
  Object.assign(configured.instance.env, nntune, { MUSIC_BOT_APP_1: APP });
  configured.instance.startAndWaitForPorts = async (options: unknown) => {
    configured.calls.push(JSON.stringify(options));
    configured.runtime.running = true;
  };
  await configured.instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 4 });
  const vars = JSON.parse(configured.calls.at(-1)!).startOptions.envVars;
  const bindings = Object.fromEntries(Object.entries(vars).filter(([name]) => name.startsWith("NNTUNE_")));
  const { NNTUNE_PLAYBACK_SESSION_ID: session, ...credentials } = bindings;
  assert.deepEqual(credentials, nntune);
  assert.match(String(session), /^[a-f0-9]{32}$/);
});

test("a slot with a missing or malformed app ID starts without a playback session", async () => {
  const nntune = { NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture_only", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com" };
  const launched = async (app: string | undefined, qualification?: true) => {
    const fresh = bot(undefined, false, 3);
    Object.assign(fresh.instance.env, nntune, { MUSIC_BOT_APP_1: app, MUSIC_BOT_APP_2: OTHER_APP });
    await fresh.instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 4, qualification });
    const vars: Record<string, string> = JSON.parse(fresh.calls[0]!).startOptions.envVars;
    return { vars, nntune: Object.fromEntries(Object.entries(vars).filter(([name]) => name.startsWith("NNTUNE_"))) };
  };
  for (const app of [undefined, "", "malformed-app", `0${APP}`, `${APP}x`, ` ${APP}`, `${APP}\n`, "4".repeat(21)]) {
    const { vars, nntune: passed } = await launched(app);
    assert.deepEqual(passed, nntune, JSON.stringify(app));
    assert.equal(vars.MUSIC_IDENTITY, "1");
    if (app) assert.ok(!Object.values(vars).includes(app), JSON.stringify(app));
    assert.deepEqual((await launched(app, true)).nntune, {});
  }
  assert.match((await launched(APP)).nntune.NNTUNE_PLAYBACK_SESSION_ID!, /^[a-f0-9]{32}$/);
});

test("only the chosen application inventory reaches a normal launch, with its guild accent", async () => {
  const [app, other] = Object.keys(emojis) as [keyof typeof emojis, keyof typeof emojis];
  const assets = emojis[app];
  for (const qualification of [undefined, true] as const) {
    const fresh = bot(undefined, false, 3, (epoch) => epoch === 4);
    Object.assign(fresh.instance.env, {
      MUSIC_BOT_APP_1: app, MUSIC_BOT_APP_2: other,
      MUSIC_PLACEHOLDER_IMAGE_URL: "https://example.com/art", MUSIC_CONTROL_HMAC: "ab".repeat(32),
      TWO_BOT: { fetch: async (request: Request) => {
        assert.equal(new URL(request.url).pathname, "/internal/music/command");
        return Response.json({ music: "1448076000000000001" });
      } },
    });
    const guild = fresh.instance.env.GUILD_MUSIC.getByName(GUILD);
    fresh.instance.env.GUILD_MUSIC.getByName = () => ({ ...guild, settings: async () => ({ accent: "cover", small_art: true }) }) as never;
    await fresh.instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 4, qualification });
    const vars = JSON.parse(fresh.calls[0]!).startOptions.envVars;
    if (qualification) {
      assert.equal(vars.MUSIC_CARD_MARKER, undefined);
      continue;
    }
    assert.deepEqual(JSON.parse(vars.MUSIC_CARD_EMOJIS), assets);
    assert.equal(vars.MUSIC_CARD_ACCENT, "cover");
    assert.equal(vars.MUSIC_CARD_ART, "small");
    assert.equal(vars.MUSIC_COMMAND_ID, "1448076000000000001");
    assert.match(vars.MUSIC_CARD_MARKER, /^[0-9a-f]{20}$/);
    const { key } = fresh.values.get("session") as { key: string };
    fresh.instance.env.GUILD_MUSIC.getByName = () => ({ ...guild, settings: async () => ({ accent: "off", small_art: false }) }) as never;
    assert.deepEqual(await fresh.instance.heartbeat(4, key, true), { accent: "off", art: "large" });
  }
});

test("a launch whose /music command ID is unreadable still starts, without the ID", async () => {
  const fresh = bot(undefined, false, 3, (epoch) => epoch === 4);
  Object.assign(fresh.instance.env, { MUSIC_BOT_APP_1: Object.keys(emojis)[0], MUSIC_CONTROL_HMAC: "ab".repeat(32),
    TWO_BOT: { fetch: async () => new Response(null, { status: 404 }) } });
  await fresh.instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 4 });
  assert.equal(JSON.parse(fresh.calls[0]!).startOptions.envVars.MUSIC_COMMAND_ID, undefined);
});

test("player launches publish and control cover, placeholder, and text-only cards", async (t) => {
  const placeholder = "https://example.com/placeholder.png";
  const invalid = "http://example.com/placeholder.png";
  const fixture = readFileSync(new URL("../../crates/music-core/tests/fixtures/card_playing.json", import.meta.url), "utf8");
  const cover = JSON.parse(fixture).components[0].components[0].accessory.media.url as string;
  const message = "300000000000000001";
  const endpoint = `https://discord.com/api/v10/channels/${A}/messages`;
  const writes: { url: string; method: string | undefined; body: ReturnType<typeof JSON.parse> }[] = [];
  t.mock.method(globalThis, "fetch", async (url: string, init: RequestInit) => {
    assert.equal(new Headers(init.headers).get("authorization"), "Bot token-1");
    writes.push({ url, method: init.method, body: JSON.parse(String(init.body)) });
    return new Response(null, { status: 204 });
  });

  for (const [setting, artwork] of [[undefined, cover], [invalid, cover], [placeholder, placeholder],
    [undefined, undefined], [invalid, undefined]]) {
    const live = bot(undefined, false);
    const { instance } = live;
    Object.assign(instance.env, { MUSIC_BOT_APP_1: APP, MUSIC_PLACEHOLDER_IMAGE_URL: setting });
    instance.env.GUILD_MUSIC.getByName = (guild) => {
      assert.equal(guild, GUILD);
      return {
        settings: async () => ({ accent: "cover", small_art: true }),
        publishCard: async (identity: number, epoch: number, update: CardUpdate) => {
          assert.deepEqual([identity, epoch], [1, 3]);
          const response = await sendCard("token-1", A, update.create ? null : message, update, () => true);
          return { status: response.status };
        },
      } as never;
    };
    await instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 3 });
    const vars = JSON.parse(live.calls[0]!).startOptions.envVars;
    const { key, cardMarker: marker } = live.values.get("session") as { key: string; cardMarker: string };
    assert.match(marker, /^[0-9a-f]{20}$/);
    assert.equal(vars.MUSIC_CARD_MARKER, marker);
    assert.equal(vars.MUSIC_CARD_ACCENT, "cover");
    assert.equal(vars.MUSIC_CARD_ART, "small");
    assert.equal(vars.MUSIC_PLACEHOLDER_IMAGE_URL, setting === placeholder ? placeholder : undefined);

    const presses: unknown[] = [];
    Object.assign(live.runtime, { getTcpPort: () => ({ fetch: async (url: string, init: RequestInit) => {
      assert.equal(url, "http://music/control");
      assert.equal(new Headers(init.headers).get("x-music-session"), key);
      presses.push(JSON.parse(String(init.body)));
      return new Response(null, { status: 204 });
    } }) });
    const publish = async (revision: number, toggle: "pause" | "play") => {
      const { components } = JSON.parse(fixture.replaceAll("twm:k3v9q2m7x4c8b1n5z6w0:41:", `twm:${marker}:${revision}:`)
        .replace(`:${revision}:pause`, `:${revision}:${toggle}`));
      const parts = components[0].components;
      if (artwork) parts[0].accessory.media.url = artwork;
      else parts.splice(0, 1, ...parts[0].components);
      const rows = parts.filter((part: { type: number }) => part.type === 1);
      const ids = rows.map((row: { components: { custom_id: string }[] }) => row.components.map((button) => button.custom_id));
      const create = revision === 1;
      const response = await instance.publishCard(3, key, new Request("http://music.internal/card", {
        method: "POST", body: JSON.stringify({ marker, create, body: { components }, fallback: null }),
      }));
      assert.equal(response.status, 204);
      assert.equal(writes.length, 1);
      const [write] = writes.splice(0);
      assert.equal(write?.url, create ? endpoint : `${endpoint}/${message}`);
      assert.equal(write?.method, create ? "POST" : "PATCH");
      assert.equal(write?.body.flags, 1 << 15);
      assert.deepEqual(write?.body.allowed_mentions, { parse: [] });
      const sent = write?.body.components[0].components;
      assert.equal(sent.find((part: { type: number }) => part.type === 9)?.accessory.media.url, artwork);
      const sentRows = sent.filter((part: { type: number }) => part.type === 1);
      assert.deepEqual(sentRows.map((row: { components: { custom_id: string }[] }) =>
        row.components.map((button: { custom_id: string }) => button.custom_id)), ids);
      return sentRows[0].components[2].custom_id as string;
    };
    const customId = await publish(1, "pause");
    const until = Date.now() + 10_000;
    assert.equal(await instance.press(3, { customId, id: message, until, identity: 1, guild: GUILD,
      channel: A, message, user: OTHER_APP, roles: [], permissions: "0" }, until), null);
    assert.deepEqual(presses, [{ action: "card", revision: "1", button: "pause" }]);
    await publish(2, "play");
  }
});

test("placeholder configuration still requires a valid player application", async () => {
  for (const app of [undefined, "invalid"]) {
    const fresh = bot(undefined, false);
    Object.assign(fresh.instance.env, { MUSIC_BOT_APP_1: app, MUSIC_PLACEHOLDER_IMAGE_URL: "https://example.com/art" });
    await fresh.instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 3 });
    assert.equal(JSON.parse(fresh.calls[0]!).startOptions.envVars.MUSIC_CARD_MARKER, undefined);
    assert.equal((fresh.values.get("session") as { cardMarker?: string }).cardMarker, undefined);
  }
});

test("only qualification launches give the SDK a longer, abortable allocation budget", async () => {
  for (const qualification of [true, undefined] as const) {
    const fresh = bot(undefined, false, 3);
    fresh.instance.startAndWaitForPorts = (async (options: {
      cancellationOptions?: { instanceGetTimeoutMS?: number; portReadyTimeoutMS?: number; abort?: AbortSignal };
    }) => {
      const cancellation = options.cancellationOptions;
      if (qualification) {
        assert.ok(cancellation);
        assert.equal(cancellation.instanceGetTimeoutMS, 40_000);
        assert.equal(cancellation.portReadyTimeoutMS, 50_000);
        assert.ok(cancellation.abort instanceof AbortSignal);
        assert.equal(cancellation.abort.aborted, false);
      } else {
        assert.equal(cancellation, undefined);
      }
      assert.equal((fresh.values.get("session") as { phase: string }).phase, "starting");
      fresh.runtime.running = true;
    }) as MusicBot["startAndWaitForPorts"];
    await fresh.instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 4, ...(qualification ? { qualification } : {}) });
    assert.deepEqual(fresh.calls, []);
    assert.equal((fresh.values.get("session") as { phase: string }).phase, "running");
  }
});

test("the private card route rejects a wrong launch key before reading the body", async () => {
  const live = bot({ ...SESSION, cardMarker: MARKER });
  const handler = MusicBot.outboundByHost![MUSIC_HOST]!;
  const env = { MUSIC_BOT: { idFromString: (id: string) => id, get: () => live.instance } };
  const context = { containerId: "container-1", className: "MusicBot", params: undefined };
  const request = (key: string, marker: string) => new Request("http://music.internal/card", {
    method: "POST", headers: { "x-music-epoch": "3", "x-music-session": key },
    body: JSON.stringify({ marker, create: true, body: { components: [] }, fallback: null }),
  });
  const wrongKey = request("0".repeat(32), MARKER);
  assert.equal((await handler(wrongKey, env, context)).status, 409);
  assert.equal(wrongKey.bodyUsed, false);
  assert.equal((await handler(request(KEY, "0".repeat(20)), env, context)).status, 409);
  const guild = live.instance.env.GUILD_MUSIC.getByName(GUILD);
  live.instance.env.GUILD_MUSIC.getByName = () => ({
    ...guild, publishCard: async (identity: number, epoch: number) => {
      assert.deepEqual([identity, epoch], [1, 3]);
      return { status: 429, after: "2" };
    },
  }) as never;
  const response = await handler(request(KEY, MARKER), env, context);
  assert.deepEqual([response.status, response.headers.get("retry-after")], [429, "2"]);
});

test("a failed or stopped launch never leaves a credentialed process holding a released lease", async () => {
  const hung = bot(undefined, false, 4);
  hung.instance.startAndWaitForPorts = async () => { hung.runtime.running = true; throw Error("ports not ready"); };
  hung.instance.destroy = async () => { hung.calls.push("destroy"); };
  await assert.rejects(hung.instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 5 }), /ports not ready/);
  assert.deepEqual(hung.calls, ["destroy"]);
  const retiring = hung.values.get("session") as { key: string; phase: string };
  assert.equal(retiring.phase, "retiring");
  assert.equal(await hung.instance.heartbeat(5, retiring.key), false);
  assert.deepEqual(hung.calls, ["destroy", "destroy"]);
  const failed = bot(undefined, false, 4);
  failed.instance.startAndWaitForPorts = async () => { throw Error("start failed"); };
  await assert.rejects(failed.instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 5 }), /start failed/);
  assert.deepEqual([failed.calls, failed.values.has("session")], [["destroy", `release ${GUILD} 1 5`], false]);

  const racing = bot(undefined, false, 4);
  let started!: () => void;
  racing.instance.startAndWaitForPorts = () => new Promise<void>((resolve) => { started = () => { racing.runtime.running = true; resolve(); }; });
  const launch = racing.instance.launch({ guild: GUILD, channel: A, identity: 1, epoch: 5 });
  await new Promise((resolve) => setImmediate(resolve));
  let confirmed = false;
  const stop = racing.instance.stopAndConfirm(5).then((value) => (confirmed = true, value));
  for (let tick = 0; tick < 5; tick++) await new Promise((resolve) => setImmediate(resolve));
  assert.equal(confirmed, false);
  started();
  await assert.rejects(launch, /stopped during launch/);
  assert.equal(await stop, true);
  assert.equal(racing.runtime.running, false);

  const beforeStart = bot(undefined, false, 4);
  const put = beforeStart.storage.put;
  beforeStart.storage.put = async (key, value) => {
    if (typeof key === "object" && key.fence === 5) assert.equal(await beforeStart.instance.stopAndConfirm(5), true);
    return put(key, value);
  };
  const session = { guild: GUILD, channel: A, identity: 1 };
  await assert.rejects(beforeStart.instance.launch({ ...session, epoch: 5 }), /stopped during launch/);
  assert.equal(beforeStart.values.has("session"), false);
  await beforeStart.instance.launch({ ...session, epoch: 6 });
  assert.equal(beforeStart.runtime.running, true);
});

test("a receipt comes only from this epoch's running process, under its own epoch", async () => {
  const answer = (epoch: string, status = 200, body: BodyInit = '{"opus_frames_sent":55}') => {
    const live = bot(SESSION);
    Object.assign(live.runtime, { getTcpPort: () => ({ fetch: async (url: string) => (
      live.calls.push(url), new Response(body, { status, headers: { "x-music-epoch": epoch } })) }) });
    return live;
  };
  assert.equal(await answer("3", 200, new Uint8Array([...new TextEncoder().encode('{"x":"'), 0xff, 0x22, 0x7d])).instance.receipt(3), null);
  assert.deepEqual(await answer("3", 200, new Uint8Array([0xef, 0xbb, 0xbf, ...new TextEncoder().encode("{}")])).instance.receipt(3),
    { status: 200, body: "\ufeff{}" });
  const live = answer("3");
  assert.deepEqual(await live.instance.receipt(3), { status: 200, body: '{"opus_frames_sent":55}' });
  assert.deepEqual(live.calls, ["http://music/receipt"]);
  assert.deepEqual(await answer("3", 503).instance.receipt(3), { status: 503, body: '{"opus_frames_sent":55}' });
  assert.equal(await answer("2").instance.receipt(3), null);
  for (const [label, live, epoch] of [["stale epoch", answer("3"), 2], ["stopped", answer("3"), 3]] as const) {
    if (label === "stopped") await live.instance.stopAndConfirm(3);
    assert.equal(await live.instance.receipt(epoch), null, label);
  }
  const starting = bot({ ...SESSION, phase: "starting" });
  assert.equal(await starting.instance.receipt(3), null);
});

test("a command's cold start retries one failed start within the same epoch and lease, inside its deadline", async () => {
  const room = { guild: GUILD, channel: A, identity: 1, epoch: 5 };
  const scripted = (...outcomes: Array<"fail" | "ok" | Promise<void>>) => {
    const fresh = bot(undefined, false, 4);
    const starts: Array<{ cancellationOptions?: { abort?: AbortSignal }; startOptions: { envVars: Record<string, string> } }> = [];
    fresh.instance.startAndWaitForPorts = (async (options: (typeof starts)[number]) => {
      starts.push(options);
      const outcome = outcomes[starts.length - 1];
      if (outcome === "fail") throw Error(`start ${starts.length} failed`);
      if (outcome !== "ok") await outcome;
      fresh.runtime.running = true;
    }) as MusicBot["startAndWaitForPorts"];
    return { ...fresh, starts };
  };
  const later = () => Date.now() + 60_000;
  const tick = async () => { for (let i = 0; i < 5; i++) await new Promise((resolve) => setImmediate(resolve)); };

  const transient = scripted("fail", "ok");
  const deadline = later();
  await transient.instance.launch(room, deadline);
  assert.equal(transient.starts.length, 2);
  assert.equal(transient.starts[0].startOptions.envVars.MUSIC_HEARTBEAT_KEY, transient.starts[1].startOptions.envVars.MUSIC_HEARTBEAT_KEY);
  assert.equal(transient.starts[1].startOptions.envVars.MUSIC_EPOCH, "5");
  assert.deepEqual(transient.calls, ["destroy"]);
  const session = transient.values.get("session") as { epoch: number; phase: string; key: string };
  assert.deepEqual([session.epoch, session.phase, session.key], [5, "running", transient.starts[1].startOptions.envVars.MUSIC_HEARTBEAT_KEY]);
  assert.equal(transient.runtime.running, true);

  const real = AbortSignal.timeout;
  const waits: number[] = [];
  AbortSignal.timeout = (ms: number) => (waits.push(ms), real.call(AbortSignal, ms));
  try {
    const bounded = scripted("fail", "ok");
    const cutoff = Date.now() + 20_000;
    await bounded.instance.launch(room, cutoff);
    assert.equal(waits.length, 1);
    assert.ok(waits[0] > 0 && waits[0] <= 17_000, String(waits[0]));
    assert.equal(bounded.starts[1].cancellationOptions?.abort instanceof AbortSignal, true);
  } finally { AbortSignal.timeout = real; }

  const twice = scripted("fail", "fail");
  await assert.rejects(twice.instance.launch(room, later()), /start 2 failed/);
  assert.equal(twice.starts.length, 2);
  assert.deepEqual([twice.calls, twice.values.has("session")], [["destroy", "destroy", `release ${GUILD} 1 5`], false]);

  for (const [label, limit, qualification] of [["no deadline", undefined, undefined], ["expired", Date.now() - 1, undefined],
    ["too little time", Date.now() + 9_000, undefined], ["unsafe deadline", Number.NaN, undefined], ["qualification", later(), true]] as const) {
    const single = scripted("fail", "ok");
    await assert.rejects(single.instance.launch({ ...room, ...(qualification ? { qualification } : {}) }, limit), /start 1 failed/, label);
    assert.equal(single.starts.length, 1, label);
    assert.deepEqual(single.calls, ["destroy", `release ${GUILD} 1 5`], label);
  }

  const wedged = scripted("fail", "ok");
  wedged.instance.destroy = async () => { wedged.calls.push("destroy"); wedged.runtime.running = true; };
  await assert.rejects(wedged.instance.launch(room, later()), /start 1 failed/);
  assert.equal(wedged.starts.length, 1);
  assert.equal((wedged.values.get("session") as { phase: string }).phase, "retiring");
  assert.ok(!wedged.calls.some((call) => call.startsWith("release")));

  const slow = scripted("fail", "ok");
  const slowDestroy = slow.instance.destroy;
  slow.instance.destroy = async () => { await slowDestroy.call(slow.instance); await new Promise((resolve) => setTimeout(resolve, 600)); };
  await assert.rejects(slow.instance.launch(room, Date.now() + 10_400), /start 1 failed/);
  assert.equal(slow.starts.length, 1);
  const stopDuring = scripted("fail", "ok");
  const destroyed = stopDuring.instance.destroy;
  stopDuring.instance.destroy = async () => { await destroyed.call(stopDuring.instance); stopDuring.instance.stopped = 5; };
  await assert.rejects(stopDuring.instance.launch(room, later()), /start 1 failed/);
  assert.equal(stopDuring.starts.length, 1);

  let failFirst!: () => void;
  const first = new Promise<void>((_, reject) => { failFirst = () => reject(Error("start 1 failed")); });
  const stoppedFirst = scripted(first);
  const launchFirst = stoppedFirst.instance.launch(room, later());
  await tick();
  const stopFirst = stoppedFirst.instance.stopAndConfirm(5);
  failFirst();
  await assert.rejects(launchFirst, /start 1 failed/);
  assert.equal(await stopFirst, true);
  assert.equal(stoppedFirst.starts.length, 1);

  let failNewer!: () => void;
  const newer = scripted(new Promise<void>((_, reject) => { failNewer = () => reject(Error("start 1 failed")); }));
  const launchNewer = newer.instance.launch(room, later());
  await tick();
  newer.values.set("fence", 6);
  failNewer();
  await assert.rejects(launchNewer, /start 1 failed/);
  assert.equal(newer.starts.length, 1);

  let finishRetry!: () => void;
  const retried = scripted("fail", new Promise<void>((resolve) => { finishRetry = resolve; }));
  const launchRetry = retried.instance.launch(room, later());
  await tick();
  assert.equal(retried.starts.length, 2);
  const stopRetry = retried.instance.stopAndConfirm(5);
  finishRetry();
  await assert.rejects(launchRetry, /stopped during launch/);
  assert.equal(await stopRetry, true);
  assert.equal(retried.starts.length, 2);
  assert.equal(retried.runtime.running, false);
  assert.equal(retried.values.has("session"), false);
});

test("enqueue hands its deadline to the cold start it shares", async () => {
  const idle = bot(undefined, false, 4);
  const seen: Array<number | undefined> = [];
  idle.instance.launch = async (_room: unknown, deadline?: number) => { seen.push(deadline); throw Error("launch failed"); };
  const expires = Date.now() + 30_000;
  await assert.rejects(idle.instance.enqueue({ guild: GUILD, channel: A, identity: 1, epoch: 5 }, A, "0".repeat(8) + "-0000-0000-0000-" + "0".repeat(12), 1000, expires), /launch failed/);
  assert.deepEqual(seen, [expires]);
});
