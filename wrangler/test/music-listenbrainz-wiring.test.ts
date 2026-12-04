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
  return { music, background, alarm: () => alarm, fire: async () => { alarm = null; await music.alarm(); } };
}

test("GuildMusic sends ListenBrainz track payloads without member identity or requester", async (t) => {
  const { music, background, alarm, fire } = guild(t, "fixture-listenbrainz");
  const outbound: unknown[] = [];
  let lookups = 0;
  t.mock.method(globalThis, "fetch", async (request: URL | Request, options?: RequestInit) => {
    if (request instanceof URL) {
      lookups++;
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
  const report = await parse(start);
  assert.ok(report);

  await music.lease(GUILD, CHANNEL);
  await music.reportPlayback(1, 2, report);
  assert.equal(lookups, 0, "stale lease does not look up track metadata");

  await music.reportPlayback(1, 1, report);
  await Promise.all(background);
  await music.reportPlayback(1, 1, { ...report, played_ms: 29_980 });
  await fire();
  assert.deepEqual(outbound, [{ listen_type: "playing_now", payload: [{ track_metadata: track }] }]);

  await music.reportPlayback(1, 1, { ...report, played_ms: 30_000 });
  await music.reportPlayback(1, 1, { ...report, played_ms: 30_000 });
  assert.equal(alarm(), STARTED * 1_000);
  await fire();
  assert.deepEqual(outbound, [
    { listen_type: "playing_now", payload: [{ track_metadata: track }] },
    { listen_type: "single", payload: [{ listened_at: STARTED, track_metadata: track }] },
  ]);
});

test("GuildMusic playback reporting makes no request when the ListenBrainz token is unset", async (t) => {
  const { music, fire } = guild(t);
  const send = t.mock.method(globalThis, "fetch", () => { throw Error("unexpected network call"); });
  await music.lease(GUILD, CHANNEL);
  const start = { recording_mbid: RECORDING, play: 1, started_at: STARTED };
  await music.reportPlayback(1, 1, start);
  await music.reportPlayback(1, 1, { ...start, played_ms: 30_000 });
  await fire();
  assert.equal(send.mock.callCount(), 0);
});
