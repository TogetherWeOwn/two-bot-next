import assert from "node:assert/strict";
import { test } from "node:test";
import {
  memberChannelPermissions, stagingVoiceDiscordObserver, stagingVoiceWebSession,
} from "../scripts/staging-voice-move-live.mjs";

const origin = "https://next.togetherweown.com";
const cookie = "s%3Asynthetic-session.signature";
const token = "synthetic-observer-token.".repeat(3);
const VIEW = 1n << 10n;
const CONNECT = 1n << 20n;
const fixture = { environment: "staging", guildId: "4".repeat(18), discordId: "5".repeat(18),
  channelIds: ["6".repeat(18), "7".repeat(18)] };

type Fetch = (url: string, init: RequestInit) => Promise<Response>;
const withUrl = (response: Response, url: string) => Object.defineProperty(response, "url", { value: url });

function discord(fixture: { guildId: string; discordId: string; channelIds: string[] }, state: {
  location: string | null; deniedIn: string; extraRoles?: string[]; voiceStatus?: number; nullChannel?: boolean;
  member?: object; overwriteType?: unknown; duplicateCode?: boolean; duplicateRole?: boolean;
}): Fetch {
  const [source, destination] = fixture.channelIds;
  const channel = (id: string) => ({
    id, guild_id: fixture.guildId, type: 2,
    permission_overwrites: [
      { id: fixture.guildId, type: 0, allow: "0", deny: String(VIEW | CONNECT) },
      { id: fixture.discordId, type: state.overwriteType ?? 1, allow: String(id === state.deniedIn ? VIEW : VIEW | CONNECT),
        deny: id === state.deniedIn ? String(CONNECT) : "0" },
    ],
  });
  return async (url, init) => {
    assert.equal(new Headers(init.headers).get("authorization"), `Bot ${token}`);
    const path = new URL(url).pathname.replace("/api/v10", "");
    if (path === `/guilds/${fixture.guildId}`) {
      return Response.json({ id: fixture.guildId, owner_id: "1".repeat(18), roles: [
        { id: fixture.guildId, permissions: String(VIEW | CONNECT) }, { id: "2".repeat(18), permissions: "8" },
        ...(state.duplicateRole ? [{ id: fixture.guildId, permissions: "0" }] : []),
      ] });
    }
    if (path === `/guilds/${fixture.guildId}/members/${fixture.discordId}`) {
      return Response.json(state.member
        ?? { user: { id: fixture.discordId }, roles: state.extraRoles ?? [], communication_disabled_until: null });
    }
    if (path === `/channels/${source}` || path === `/channels/${destination}`) return Response.json(channel(path.split("/")[2]));
    if (path === `/guilds/${fixture.guildId}/voice-states/${fixture.discordId}`) {
      if (state.voiceStatus) return Response.json({ message: "nope", code: 0 }, { status: state.voiceStatus });
      if (state.nullChannel) return Response.json({ guild_id: fixture.guildId, user_id: fixture.discordId, channel_id: null });
      if (state.duplicateCode) return new Response('{"message":"x","code":10007,"code":10065}', { status: 404 });
      if (state.location === null) return Response.json({ message: "Unknown Voice State", code: 10065 }, { status: 404 });
      return Response.json({ guild_id: fixture.guildId, user_id: fixture.discordId, channel_id: state.location });
    }
    throw new Error(`unexpected ${path}`);
  };
}

test("the Web session sends the member cookie only to the companion and move routes", async () => {
  const sent: { url: string; init: RequestInit }[] = [];
  const session = stagingVoiceWebSession({
    discordId: "1".repeat(18), cookie,
    fetch: async (url: string, init: RequestInit) => {
      sent.push({ url, init });
      return withUrl(Response.json({ ok: true, request_id: "r", result: { outcome: "moved" } }), url);
    },
  });
  assert.throws(() => session.request(`${origin}/elsewhere`, {}), /unconfirmed/);
  await session.request(`${origin}/__probe/voice-move/session`,
    { method: "POST", headers: { origin }, redirect: "follow", dispatcher: {} } as RequestInit);
  assert.equal("dispatcher" in sent[0].init, false, "the caller cannot pick where the cookie goes");
  const signal = new AbortController().signal;
  const moved = await session.move({ channelId: "3".repeat(18), signal });
  assert.deepEqual(moved, { status: 200, body: { ok: true, request_id: "r", result: { outcome: "moved" } } });
  assert.equal(sent[1].url, `${origin}/__probe/voice-move`);
  // The move body is a one-shot stream, so Fetch cannot replay it.
  assert.ok(sent[1].init.body instanceof ReadableStream);
  assert.equal(await new Response(sent[1].init.body).text(), JSON.stringify({ channel_id: "3".repeat(18) }));
  for (const { init } of sent) {
    // Never follow a redirect with the member's cookie, whatever the caller asked.
    assert.equal(init.redirect, "error");
    const headers = new Headers(init.headers);
    assert.equal(headers.get("cookie"), `__Host-two_session=${cookie}`);
    assert.equal(headers.get("origin"), origin);
  }
  for (const bad of ["", "a b", "x;y=z", "short", "é".repeat(20)]) assert.throws(() =>
    stagingVoiceWebSession({ discordId: "1".repeat(18), cookie: bad }), /unconfirmed/);
});

test("the Web move refuses a rotated session, a redirect or duplicate keys as an unconfirmed body", async () => {
  for (const [response, final] of [
    [Response.json({ ok: true }, { headers: { "set-cookie": "x=y" } }), true],
    [Response.json({ ok: true }), false],
    [new Response('{"ok":true,"request_id":"r","result":{"outcome":"moved","outcome":"not_permitted"}}',
      { headers: { "content-type": "application/json" } }), true],
  ] as const) {
    const session = stagingVoiceWebSession({
      discordId: "1".repeat(18), cookie,
      fetch: async (url: string) => withUrl(response, final ? url : `${origin}/signin`),
    });
    const { body } = await session.move({ channelId: "3".repeat(18), signal: new AbortController().signal });
    assert.equal(body, null);
  }
});

test("effective Connect follows owner, administrator, overwrites and timeout", () => {
  const guild = { id: "10", owner_id: "11", roles: [{ id: "10", permissions: String(VIEW | CONNECT) },
    { id: "12", permissions: "8" }, { id: "13", permissions: "0" }] };
  const member = { roles: ["13"], communication_disabled_until: null };
  const channel = { permission_overwrites: [
    { id: "10", type: 0, allow: "0", deny: String(CONNECT) },
    { id: "13", type: 0, allow: String(CONNECT), deny: "0" },
    { id: "20", type: 1, allow: "0", deny: String(VIEW) },
  ] };
  const can = (args: object) => {
    const { admin, permissions } = memberChannelPermissions({ guild, member, channel, discordId: "20", now: 0, ...args });
    return admin || ((permissions & VIEW) !== 0n && (permissions & CONNECT) !== 0n);
  };
  assert.equal(can({}), false, "member deny of View wins");
  assert.equal(can({ discordId: "21" }), true, "role allow beats @everyone deny");
  assert.equal(can({ discordId: "11" }), true, "owner");
  assert.equal(can({ member: { roles: ["12"], communication_disabled_until: null } }), true, "administrator");
  for (const member of [{ roles: ["13"] }, { roles: ["13"], communication_disabled_until: "0" },
    { roles: ["13"], communication_disabled_until: { toString: null, valueOf: null } }]) {
    assert.throws(() => can({ discordId: "21", member }), /unconfirmed/, "unreadable timeout evidence");
  }
  assert.equal(can({ discordId: "21", member: { roles: ["13"], communication_disabled_until: new Date(10).toISOString() } }),
    false, "timed out");
});

test("the observer reads occupancy and Connect and waits for the custodian's departure", async () => {
  const [source, destination] = fixture.channelIds;
  const state = { location: source as string | null, deniedIn: source };
  const announced: string[] = [];
  let pauses = 0;
  const observer = stagingVoiceDiscordObserver({
    fixture, token, fetch: discord(fixture, state), now: () => 1_800_000_000_000,
    announce: (checkpoint: string) => announced.push(checkpoint),
    pause: async () => { pauses += 1; if (pauses === 2) state.location = null; },
  });
  const signal = new AbortController().signal;
  const { source: a, destination: b } = await observer.readChannels({ signal });
  assert.deepEqual([a.canConnect, a.connectedChannelId, a.channelType], [false, source, 2]);
  assert.deepEqual([b.canConnect, b.connectedChannelId, b.channelId], [true, source, destination]);
  assert.equal(a.observedAt, new Date(1_800_000_000_000).toISOString());

  const gone = await observer.observe({ checkpoint: "before:not_connected", channelId: destination, signal });
  assert.equal(gone.connectedChannelId, null);
  assert.equal(pauses, 2);
  assert.deepEqual(announced, ["before:not_connected"]);

  state.location = "8".repeat(18);
  await assert.rejects(observer.observe({ checkpoint: "after:moved", channelId: destination, signal }), /unconfirmed/);
  for (const change of [{ voiceStatus: 404 }, { nullChannel: true }, { extraRoles: ["9".repeat(18)] },
    { overwriteType: "1" }, { duplicateCode: true, location: null }, { duplicateRole: true },
    { member: { user: { id: fixture.discordId }, roles: [], communication_disabled_until: "soon" } }]) {
    const failing = stagingVoiceDiscordObserver({ fixture, token,
      fetch: discord(fixture, { ...state, location: source, ...change }) });
    await assert.rejects(failing.readChannels({ signal }), /unconfirmed/, JSON.stringify(change));
  }
  await assert.rejects(observer.readChannels({} as { signal: AbortSignal }), /unconfirmed/, "a deadline is required");
  assert.throws(() => stagingVoiceDiscordObserver({ fixture, token: `${token}\0` }), /unconfirmed/);
});

test("a failed Discord read cancels its siblings and an aborted departure poll stops at once", async () => {
  const pending: AbortSignal[] = [];
  const observer = stagingVoiceDiscordObserver({ fixture, token, fetch: async (url: string, init: RequestInit) => {
    if (url.endsWith(`/guilds/${fixture.guildId}`)) return Response.json({ message: "rate limited" }, { status: 429 });
    pending.push(init.signal!);
    return new Promise<Response>((_, reject) => init.signal!.addEventListener("abort", () => reject(init.signal!.reason)));
  } });
  await assert.rejects(observer.readChannels({ signal: new AbortController().signal }), /unconfirmed/);
  assert.ok(pending.length > 0 && pending.every((signal) => signal.aborted));

  const waiting = stagingVoiceDiscordObserver({
    fixture, token, fetch: discord(fixture, { location: fixture.channelIds[1], deniedIn: fixture.channelIds[0] }),
  });
  const controller = new AbortController();
  const started = performance.now();
  setTimeout(() => controller.abort(new Error("checkpoint elapsed")), 20);
  await assert.rejects(waiting.observe({ checkpoint: "before:not_connected", channelId: fixture.channelIds[1],
    signal: controller.signal }));
  assert.ok(performance.now() - started < 500);
});
