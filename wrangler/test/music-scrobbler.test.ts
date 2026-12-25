import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";
import { format, inspect } from "node:util";
import { newPlay, Scrobbler, Secret, type Track } from "../src/music/scrobbler.ts";
import { credential, fixture, workerdOutbox } from "./fixtures/music-scrobbler.ts";

const { track_metadata: track } = JSON.parse(readFileSync(
  new URL("../../crates/music-core/tests/fixtures/listen.json", import.meta.url), "utf8",
)) as { track_metadata: Track };
const canary = { name: "canary-display-728", id: "987654321021345678", nick: "canary-nick-728", search: "canary-search-728" };
const memberTrack = {
  ...track, requester: canary, listened_at: 4, duration_ms: 20,
  additional_info: { ...track.additional_info, member_id: canary.id },
};
const week = 7 * 24 * 60 * 60 * 1_000;
test("PR7 sends exact track-only JSON for playing_now, single and import", async (t) => {
  const { open, requests, rows } = fixture(t);
  const scrobbler = open();
  const play = newPlay();
  const second = newPlay();
  assert.notEqual(play.play_uuid, second.play_uuid);
  await scrobbler.playingNow(memberTrack);
  assert.equal(rows().length, 0);
  assert.equal(await scrobbler.record(play, memberTrack, 200_000, 99_999), false);
  assert.equal(await scrobbler.record(play, memberTrack, 200_000, 100_000), true);
  assert.equal(rows()[0]?.play_uuid, play.play_uuid);
  const listen = { listened_at: play.startedAt, track_metadata: track };
  assert.deepEqual(JSON.parse(rows()[0]?.payload as string), listen);
  await scrobbler.alarm();
  assert.equal(rows().length, 0);
  const third = newPlay();
  assert.equal(await scrobbler.record(second, memberTrack, 600_000, 239_999), false);
  assert.equal(await scrobbler.record(second, memberTrack, 600_000, 240_000), true);
  await scrobbler.record(second, memberTrack, 600_000, 240_000);
  await scrobbler.record(third, memberTrack, 600_000, 240_000);
  assert.deepEqual(rows().map((row) => row.play_uuid), [second.play_uuid, third.play_uuid]);
  await scrobbler.alarm();
  assert.equal(rows().length, 0);
  assert.equal(requests.length, 3);
  const expected = [
    { listen_type: "playing_now", payload: [{ track_metadata: track }] },
    { listen_type: "single", payload: [listen] },
    { listen_type: "import", payload: [listen, listen] },
  ];
  for (const [index, request] of requests.entries()) {
    assert.equal(request.url, "https://api.listenbrainz.org/1/submit-listens");
    assert.equal(request.method, "POST");
    assert.equal(request.redirect, "manual");
    assert.deepEqual([...request.headers], [["authorization", `Token ${credential}`], ["content-type", "application/json"]]);
    assert.deepEqual(await request.json(), expected[index]);
  }
});

test("workerd wakes the SQLite outbox through its native alarm", { timeout: 10_000 }, async (t) => {
  const { mf, submitted } = workerdOutbox(t);
  const response = await mf.dispatchFetch("https://fixture.invalid", { method: "POST", body: JSON.stringify(track) });
  assert.equal(response.status, 204);
  assert.deepEqual(await submitted, { listen_type: "single", payload: [{ listened_at: 1700000000, track_metadata: track }] });
});

test("permanent listen rejection isolates one row while the good listen drains", async (t) => {
  t.mock.method(console, "warn", () => {});
  const { open, rows, metrics, requests } = fixture(t, async (request) => {
    const { payload } = await request.json();
    if (payload.length > 1) return new Response(null, { status: 413 });
    const status = payload[0].track_metadata.track_name === "Rejected fixture" ? 400 : 200;
    return new Response(null, { status });
  });
  const scrobbler = open();
  await scrobbler.record(newPlay(), { ...track, track_name: "Rejected fixture" }, 10, 5);
  await scrobbler.record(newPlay(), track, 10, 5);
  await scrobbler.alarm();
  assert.equal(rows().length, 2);
  const reopened = open();
  await reopened.alarm();
  assert.equal(rows().length, 1);
  await reopened.alarm();
  assert.equal(rows().length, 0);
  assert.deepEqual(metrics, [["music_scrobble_dropped", 1]]);
  assert.equal(requests.length, 3);
});

test("auth rejection pauses delivery and an oversized reset cannot block it indefinitely", async (t) => {
  t.mock.method(console, "warn", () => {});
  const { open, rows, advance, due, requests } = fixture(t, () => requests.length === 1
    ? new Response(null, { status: 401 })
    : new Response(null, { status: 429, headers: { "X-RateLimit-Reset-In": "8640000000000" } }));
  const scrobbler = open();
  const day = week / 7;
  await scrobbler.record(newPlay(), track, 10, 5);
  await scrobbler.alarm();
  assert.equal(due(), Date.now() + day);
  await scrobbler.alarm();
  assert.equal(requests.length, 1);
  advance(day);
  await scrobbler.alarm();
  await scrobbler.record(newPlay(), track, 10, 5);
  advance(week - day);
  await scrobbler.alarm();
  assert.equal(requests.length, 2);
  assert.equal(rows().length, 1);
  assert.equal(due(), Date.now() + day);
});

test("PR7 retries 429, 5xx and an ambiguous transport failure without exposing details", async (t) => {
  const logs: string[] = [];
  t.mock.method(console, "warn", (...parts: string[]) => logs.push(format(...parts)));
  const echoed = JSON.stringify({ credential, canary, track });
  const { open, rows, due, advance, requests, metrics } = fixture(t, () => {
    switch (requests.length) {
      case 1: return new Response(echoed, { status: 429, headers: { "X-RateLimit-Reset-In": "17" } });
      case 2: return new Response(echoed, { status: 503 });
      case 3: throw new Error(echoed);
      default: return new Response();
    }
  });
  let scrobbler = open();
  await scrobbler.record(newPlay(), memberTrack, 10_000, 5_000);
  const pending = rows();
  await scrobbler.alarm();
  assert.equal(due(), Date.now() + 17_000);
  scrobbler = open();
  advance(16_999);
  await scrobbler.playingNow(memberTrack);
  await scrobbler.alarm();
  assert.equal(requests.length, 1);
  assert.deepEqual(rows(), pending);
  advance(1);
  await scrobbler.alarm();
  assert.equal(due(), Date.now() + 60_000);
  advance(60_000);
  await scrobbler.alarm();
  assert.deepEqual(metrics, [["music_scrobble_duplicate_risk", 1]]);
  assert.deepEqual(rows(), pending);
  advance(60_000);
  await scrobbler.alarm();
  assert.equal(requests.length, 4);
  assert.equal(rows().length, 0);
  assert.deepEqual(logs, ["music_scrobble_retry rate_limit", "music_scrobble_retry upstream", "music_scrobble_retry transport"]);
  const secret = new Secret(credential);
  assert.equal(String(secret), "[REDACTED]");
  for (const text of [inspect(secret, { showHidden: true }), inspect(scrobbler), JSON.stringify(secret)]) {
    assert.equal(text.includes(credential), false);
  }
});

test("outbox counts oldest-first overflow and expiry and drains at most 1000 per alarm", async (t) => {
  const { db, open, rows, metrics, requests, advance, due } = fixture(t);
  const scrobbler = open();
  const old = newPlay();
  await scrobbler.record(old, track, 10, 5);
  const payload = rows()[0]?.payload as string;
  const insert = db.prepare("INSERT INTO scrobble_outbox VALUES (?, ?, ?)");
  for (let i = 1; i < 5_000; i++) insert.run(newPlay().play_uuid, Date.now(), payload);
  advance(1);
  const newest = newPlay();
  await scrobbler.record(newest, track, 10, 5);
  assert.equal(rows().length, 5_000);
  assert.equal(rows().some((row) => row.play_uuid === old.play_uuid), false);
  assert.deepEqual(metrics, [["music_scrobble_dropped", 1]]);
  await scrobbler.alarm();
  assert.equal((await requests[0]?.json()).payload.length, 1_000);
  assert.equal(rows().length, 4_000);
  assert.equal(due(), Date.now());
  advance(week - 1);
  await scrobbler.alarm();
  assert.deepEqual(metrics, [["music_scrobble_dropped", 1], ["music_scrobble_dropped", 3_999]]);
  assert.equal((await requests[1]?.json()).listen_type, "single");
  assert.equal(rows().length, 0);
});

test("invalid inputs and a missing binding produce neither a request nor a stored listen", async (t) => {
  const { open, rows, requests } = fixture(t);
  const disabled = open({});
  const scrobbler = open();
  const play = newPlay();
  assert.equal(await disabled.record(play, track, 10, 5), false);
  assert.equal(await open({ LISTENBRAINZ_TOKEN: credential + "\n" }).record(play, track, 10, 5), false);
  assert.equal(await scrobbler.record(play, track, NaN, 5), false);
  assert.equal(await scrobbler.record(play, { ...track, track_name: "🎵".repeat(3_000) }, 10, 5), false);
  assert.equal(await scrobbler.record(play, { ...track, track_name: canary }, 10, 5), false);
  assert.equal(await scrobbler.record(play, { ...track, additional_info: { ...track.additional_info, artist_mbids: [canary.id] } }, 10, 5), false);
  assert.deepEqual(rows(), []);
  assert.deepEqual(requests, []);
});

test("playingNow catches wake failures without rejecting waitUntil or leaking secrets", async (t) => {
  const logs: string[] = [];
  t.mock.method(console, "warn", (...parts: string[]) => logs.push(format(...parts)));
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const sql = {
    exec(query: string, ...args: (string | number)[]) {
      const rows = db.prepare(query).all(...args);
      return { toArray: () => rows, one: () => rows[0] };
    },
  } as unknown as SqlStorage;
  let shouldFailWake = false;
  let sends = 0;
  const scrobbler = new Scrobbler(
    { sql },
    { LISTENBRAINZ_TOKEN: credential },
    {
      wake: async () => {
        if (shouldFailWake) throw new Error(`alarm failed for ${credential}`);
      },
      count: () => {},
      send: async () => {
        sends += 1;
        return new Response();
      },
    },
  );
  await scrobbler.record(newPlay(), memberTrack, 10_000, 5_000);
  shouldFailWake = true;
  await scrobbler.playingNow(memberTrack);
  assert.equal(logs.includes("music_scrobble_playing_now_failed"), true);
  assert.equal(logs.some((line) => line.includes(credential) || line.includes(canary.id)), false);
  shouldFailWake = false;
  await scrobbler.playingNow(memberTrack);
  assert.equal(sends, 2);
});
