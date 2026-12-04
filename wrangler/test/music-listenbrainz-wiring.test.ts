import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { GuildMusic, type MusicEnv } from "../src/music/guild.ts";
import { playbackReport } from "../src/music/listen.ts";

const GUILD = "100000000000000001";
const CHANNEL = "200000000000000001";
const MEMBER = "300000000000000001";
const RECORDING = "10000000-0000-4000-8000-000000000001";
const RELEASE = "10000000-0000-4000-8000-000000000002";
const ARTIST = "10000000-0000-4000-8000-000000000003";
const STARTED = 1_800_000_000;
const track = {
  track_name: "Track", artist_name: "Artist", release_name: "Album",
  additional_info: { recording_mbid: RECORDING, release_mbid: RELEASE, artist_mbids: [ARTIST] },
};
function guild(t: TestContext, token?: string) {
  t.mock.method(Date, "now", () => STARTED * 1_000);
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  let alarm: number | null = null;
  const background: Promise<unknown>[] = [];
  const ctx = {
    storage: {
      sql: { exec: (query: string, ...args: (string | number | null)[]) => {
        const rows = db.prepare(query).all(...args);
        return { toArray: () => rows, one: () => rows[0] };
      } },
      getAlarm: async () => alarm,
      setAlarm: async (at: number) => { alarm = at; },
    },
    id: { equals: (other: string) => other === GUILD },
    waitUntil: (promise: Promise<unknown>) => background.push(promise),
  };
  const env = {
    GUILD_MUSIC: { idFromName: (name: string) => name },
    MUSIC_GUILD_ID: GUILD, MUSIC_POOL_SIZE: "1",
    NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture",
    ...(token ? { LISTENBRAINZ_TOKEN: token } : {}),
  } as unknown as MusicEnv;
  const music = new GuildMusic(ctx as unknown as DurableObjectState, env);
  return { music, env, background, alarm: () => alarm, fire: async () => { alarm = null; await music.alarm(); } };
}
test("GuildMusic sends ListenBrainz track payloads without member identity or requester", async (t) => {
  const { music, background, alarm, fire } = guild(t, "fixture-listenbrainz");
  const outbound: unknown[] = [];
  const fetchCalls = t.mock.method(globalThis, "fetch", async (request: URL | Request, options?: RequestInit) => {
    if (request instanceof URL) {
      assert.equal(request.href, `https://nntune.com/v1/tracks/${RECORDING}`);
      assert.equal(new Headers(options?.headers).get("authorization"), "Bearer ntk_fixture");
      return Response.json({
        mbid: RECORDING, title: "Track", artist: "Artist", release: "Album",
        release_mbid: RELEASE, artist_mbid: ARTIST, duration_ms: 60_000,
        member_id: MEMBER, member_name: "Fixture Member", requester: MEMBER,
      });
    }
    assert.equal(request.url, "https://api.listenbrainz.org/1/submit-listens");
    assert.equal(request.headers.get("authorization"), "Token fixture-listenbrainz");
    outbound.push(await request.json());
    return new Response(null, { status: 200 });
  });
  const start = { recording_mbid: RECORDING, play: 1, started_at: STARTED };
  const parse = (payload: unknown) => playbackReport(new Request("https://music.internal/listen", {
    method: "POST", body: JSON.stringify(payload),
  }));
  assert.equal(await parse({ ...start, requester: MEMBER }), undefined);
  await music.lease(GUILD, CHANNEL);
  await music.reportPlayback(1, 2, start);
  assert.equal(fetchCalls.mock.callCount(), 0, "stale lease does not look up track metadata");
  await music.reportPlayback(1, 1, start);
  await Promise.all(background);
  await music.reportPlayback(1, 1, { ...start, played_ms: 29_980 });
  await fire();
  assert.deepEqual(outbound, [{ listen_type: "playing_now", payload: [{ track_metadata: track }] }]);
  await music.reportPlayback(1, 1, { ...start, played_ms: 30_000 });
  await music.reportPlayback(1, 1, { ...start, played_ms: 30_000 });
  assert.equal(alarm(), STARTED * 1_000);
  await fire();
  assert.deepEqual(outbound, [
    { listen_type: "playing_now", payload: [{ track_metadata: track }] },
    { listen_type: "single", payload: [{ listened_at: STARTED, track_metadata: track }] },
  ]);
});

test("Without a ListenBrainz token, playback reports only the radio start to enabled history", async (t) => {
  const { music, env, fire } = guild(t);
  const send = t.mock.method(globalThis, "fetch", () => { throw Error("unexpected network call"); });
  const writes: unknown[] = [];
  env.MUSIC_CONTROL_HMAC = "ab".repeat(32);
  env.TWO_BOT = { fetch: async (request: Request) => (writes.push(await request.json()), new Response(null, { status: 204 })) } as Fetcher;
  await music.lease(GUILD, CHANNEL);
  const start = { recording_mbid: RECORDING, play: 1, started_at: STARTED };
  const history = { played_at_us: STARTED * 1_000_000, source: "radio", requester_user_id: null, requested_at_ms: null };
  const report = await playbackReport(new Request("https://music.internal/listen", {
    method: "POST", body: JSON.stringify({ ...start, history }),
  }));
  assert.ok(report);
  await music.reportPlayback(1, 1, report);
  assert.deepEqual(writes, []);
  env.MUSIC_HISTORY = "1";
  await music.reportPlayback(1, 1, report);
  await music.reportPlayback(1, 1, { ...start, played_ms: 30_000 });
  await fire();
  assert.deepEqual(writes, [{ guild_id: GUILD, operation: { action: "record", requested_at_ms: null, play: {
    recording_mbid: RECORDING, played_at_us: history.played_at_us, source: "radio", requester_user_id: null,
  } } }]);
  assert.equal(send.mock.callCount(), 0);
});
