import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test, type TestContext } from "node:test";
import { runStagingVoiceMoveEntry } from "../scripts/staging-voice-move-entry.mjs";
import {
  bindLiveStagingVoiceMoveProvider, isLiveStagingVoiceMoveInputs, memberChannelPermissions,
  stagingVoiceDiscordObserver, stagingVoiceWebSession,
} from "../scripts/staging-voice-move-live.mjs";
import { mockVoiceMoveWindow } from "./fixtures/staging-voice-move.ts";

const origin = "https://next.togetherweown.com";
const cookie = "s%3Asynthetic-session.signature";
const token = "synthetic-observer-token.".repeat(3);
const VIEW = 1n << 10n;
const CONNECT = 1n << 20n;
const revision = { version_id: "11111111-2222-3333-4444-555555555555", commit: "b".repeat(40) };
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

function liveRun(t: TestContext, qualified = true, rolledOut = false) {
  let companionReads = 0;
  const dir = mkdtempSync(join(tmpdir(), "staging-voice-move-live-"));
  t.after(() => rmSync(dir, { recursive: true }));
  const { args, signed } = mockVoiceMoveWindow();
  const { fixture, ready, evidence, caller, now } = args;
  const [source, destination] = fixture.channelIds;
  writeFileSync(join(dir, "ready.jsonl"), JSON.stringify(ready) + "\n");
  writeFileSync(join(dir, "staging-voice-move-start.jsonl"), JSON.stringify(evidence.previousReady) + "\n");
  writeFileSync(join(dir, "staging-voice-move-stop.jsonl"), JSON.stringify(evidence.previousOff) + "\n");
  const sampledAt = now() - 60_000;
  const soakReceipt = {
    schema: "staging-soak/1", status: "sampled", sha: revision.commit, workerVersion: revision.version_id,
    deployedAt: new Date(sampledAt - 31 * 60_000).toISOString(), deployRunId: 100, deployAttempt: 1,
    e2eRunId: 200, e2eAttempt: 1, e2eCompletedAt: new Date(sampledAt - 30 * 60_000).toISOString(),
    floorAt: new Date(sampledAt).toISOString(),
    sample: { workerVersion: revision.version_id, observedAt: new Date(sampledAt).toISOString(), requests: 50, errors: 0 },
  };
  const qualification = { ...structuredClone(soakReceipt), verdict: qualified ? "qualified" : "pending" };
  const env = {
    STAGING_VOICE_MOVE_PROOF: "true",
    GITHUB_RUN_ID: ready.use.runId, GITHUB_RUN_ATTEMPT: String(ready.use.runAttempt),
    STAGING_USE_RECEIPT: join(dir, "ready.jsonl"), STAGING_USE_EXPIRES_AT: String(ready.use.expiresAt),
    STAGING_USE_SHA: ready.sha, STAGING_USE_DEPLOYMENT: ready.deploymentId,
    STAGING_VOICE_MOVE_PREVIOUS_DIR: dir,
    STAGING_WORKER_URL: "https://two-bot-next-staging.5150.workers.dev",
    OWNERSHIP_CONTROL_TOKEN: "synthetic".repeat(5),
    STAGING_VOICE_MOVE_FIXTURE: JSON.stringify(fixture),
    STAGING_VOICE_MOVE_WEB_REVISION: JSON.stringify(revision),
    STAGING_VOICE_MOVE_WEB_QUALIFICATION: JSON.stringify(qualification),
    STAGING_VOICE_MOVE_WEB_SOAK_RECEIPT: JSON.stringify(soakReceipt),
    STAGING_VOICE_MOVE_WEB_SESSION: cookie,
    STAGING_VOICE_MOVE_OBSERVER_TOKEN: token,
  };
  const discordState = { location: source as string | null, deniedIn: source };
  const readDiscord = discord(fixture, discordState);
  const fetch = async (url: string, init: RequestInit) => {
    if (url.startsWith("https://discord.com/")) return readDiscord(url, init);
    assert.equal(new Headers(init.headers).get("cookie"), `__Host-two_session=${cookie}`);
    if (url === `${origin}/__probe/voice-move/session`) {
      // A rollout after preflight serves another Worker version to the per-move check.
      const served = rolledOut && ++companionReads > 1 ? { ...revision, version_id: "9".repeat(8) + revision.version_id.slice(8) } : revision;
      return withUrl(Response.json({ matched: true, revision: served, observed_at: new Date(now()).toISOString() },
        { headers: { "cache-control": "private, no-store" } }), url);
    }
    assert.equal(url, `${origin}/__probe/voice-move`);
    const { channel_id: channelId } = JSON.parse(await new Response(init.body).text());
    const { status, body } = await caller.move({ channelId, signal: init.signal! });
    if (body.result.outcome === "moved") discordState.location = channelId;
    return withUrl(Response.json(body, { status }), url);
  };
  const announced: string[] = [];
  const provider = bindLiveStagingVoiceMoveProvider(env, {
    fetch, now, control: args.control,
    announce(checkpoint: string) {
      announced.push(checkpoint);
      // The ordinary-member custodian leaves B when cued.
      if (checkpoint === "before:not_connected") {
        discordState.location = null;
        void args.observe({ checkpoint, channelId: destination, signal: new AbortController().signal });
      }
    },
  });
  return { env, provider, signed, announced };
}

test("the live provider drives A to B, the refused return and the disconnected move over injected transports", async (t) => {
  const { env, provider, signed, announced } = liveRun(t);
  // Injected fetch and control are fakes, so the verdict stays mock.
  assert.equal(await runStagingVoiceMoveEntry(env, provider), "passed");
  assert.equal(signed.length, 3);
  assert.deepEqual(announced, ["before:moved", "after:moved", "before:not_permitted", "after:not_permitted",
    "before:not_connected", "after:not_connected"]);
});

test("the live provider refuses an unqualified Web revision and missing protected inputs", async (t) => {
  const rolledOut = liveRun(t, true, true);
  assert.equal(await runStagingVoiceMoveEntry(rolledOut.env, rolledOut.provider), "failed");
  assert.equal(rolledOut.signed.length, 0, "no move reaches an unpinned Web revision");
  const unqualified = liveRun(t, false);
  assert.equal(await runStagingVoiceMoveEntry(unqualified.env, unqualified.provider), "failed");
  assert.equal(unqualified.signed.length, 0);
  for (const name of ["STAGING_VOICE_MOVE_FIXTURE", "STAGING_VOICE_MOVE_WEB_SESSION",
    "STAGING_VOICE_MOVE_OBSERVER_TOKEN", "STAGING_VOICE_MOVE_PREVIOUS_DIR"]) {
    const run = liveRun(t);
    const env = { ...run.env, [name]: "" };
    assert.equal(await runStagingVoiceMoveEntry(env, bindLiveStagingVoiceMoveProvider(env)), "failed", name);
    assert.equal(run.signed.length, 0);
  }
});

test("only real transports and a pinned staging Worker mark the inputs live", (t) => {
  const run = liveRun(t);
  // The real clock reads these records, so date the sample in the past.
  const sampled = new Date(Date.now() - 60_000).toISOString();
  const redate = (name: string) => {
    const record = JSON.parse(run.env[name as keyof typeof run.env]);
    record.sample.observedAt = sampled;
    return JSON.stringify(record);
  };
  const env = { ...run.env, STAGING_VOICE_MOVE_WEB_QUALIFICATION: redate("STAGING_VOICE_MOVE_WEB_QUALIFICATION"),
    STAGING_VOICE_MOVE_WEB_SOAK_RECEIPT: redate("STAGING_VOICE_MOVE_WEB_SOAK_RECEIPT") };
  const inputs = bindLiveStagingVoiceMoveProvider(env)();
  assert.equal(isLiveStagingVoiceMoveInputs(inputs), true);
  assert.equal(isLiveStagingVoiceMoveInputs({ ...inputs }), false);
  assert.throws(() => Object.assign(inputs, { control: async () => ({}) }), TypeError, "adapters cannot be swapped");
  t.mock.method(globalThis, "fetch", async () => new Response());
  assert.equal(isLiveStagingVoiceMoveInputs(bindLiveStagingVoiceMoveProvider(env, { fetch: globalThis.fetch })()), false,
    "a process-wide fetch mock is not live");
  assert.equal(isLiveStagingVoiceMoveInputs(bindLiveStagingVoiceMoveProvider(env, { fetch: async () => new Response() })()),
    false);
  assert.throws(() => bindLiveStagingVoiceMoveProvider({
    ...env, STAGING_WORKER_URL: "https://two-bot-next-staging.other.workers.dev",
  })(), /unconfirmed/);
});
