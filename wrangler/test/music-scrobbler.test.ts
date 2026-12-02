import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { format, inspect } from "node:util";
import { Miniflare, convertV4MiniflareOptions } from "miniflare";
import { newPlay, Scrobbler, Secret, type Track } from "../src/music/scrobbler.ts";

const { track_metadata: track } = JSON.parse(readFileSync(
  new URL("../../crates/music-core/tests/fixtures/listen.json", import.meta.url), "utf8",
)) as { track_metadata: Track };
const credential = ["fixture", "ListenBrainz", "credential"].join("-");
const canary = { name: "canary-display-728", id: "987654321021345678", nick: "canary-nick-728", search: "canary-search-728" };
const memberTrack = {
  ...track, requester: canary, listened_at: 4, duration_ms: 20,
  additional_info: { ...track.additional_info, member_id: canary.id },
};
const week = 7 * 24 * 60 * 60 * 1_000;

function fixture(t: TestContext, respond = (_request: Request): Response | Promise<Response> => new Response()) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const sql = { exec(query: string, ...args: (string | number)[]) {
    const stmt = db.prepare(query);
    if (stmt.columns().length) {
      const rows = stmt.all(...args);
      return { toArray: () => rows };
    }
    stmt.run(...args);
    return { toArray: () => [] };
  } } as unknown as SqlStorage;
  const requests: Request[] = [];
  const metrics: [string, number][] = [];
  let due = 0;
  let now = 1_800_000_000_000;
  t.mock.method(Date, "now", () => now);
  const open = (env = { LISTENBRAINZ_TOKEN: credential }) => new Scrobbler(
    { sql }, env, async (at) => { due = at; }, (name, count) => metrics.push([name, count]),
    async (request) => { requests.push(request.clone()); return respond(request); },
  );
  const rows = () => db.prepare("SELECT * FROM scrobble_outbox ORDER BY rowid").all();
  return { db, open, rows, requests, metrics, due: () => due, advance: (ms: number) => { now += ms; } };
}

test("PR7 sends exact track-only JSON for playing_now, single and import", async (t) => {
  const { open, requests, rows, due } = fixture(t);
  const scrobbler = open();
  const play = newPlay();
  const second = newPlay();
  assert.notEqual(play.play_uuid, second.play_uuid);
  await scrobbler.playingNow(memberTrack);
  assert.equal(rows().length, 0);
  assert.equal(await scrobbler.record(play, memberTrack, 200_000, 99_999), false);
  assert.equal(await scrobbler.record(play, memberTrack, 200_000, 100_000), true);
  assert.equal(due(), Date.now());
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
  const { promise: submitted, resolve } = Promise.withResolvers<unknown>();
  const source = readFileSync(new URL("../src/music/scrobbler.ts", import.meta.url), "utf8");
  const mf = new Miniflare(convertV4MiniflareOptions({
    modules: true, compatibilityDate: "2026-09-29",
    durableObjects: { OUTBOX: { className: "Outbox", useSQLite: true } },
    bindings: { LISTENBRAINZ_TOKEN: credential },
    serviceBindings: { SINK: async (r: Request) => { resolve(await r.json()); return new Response(); } },
    script: `${stripTypeScriptTypes(source)}
      import { DurableObject } from "cloudflare:workers";
      export class Outbox extends DurableObject {
        scrobbler = new Scrobbler(this.ctx.storage, this.env, at => this.ctx.storage.setAlarm(at),
          () => {}, request => this.env.SINK.fetch(request));
        async fetch(request) {
          await this.scrobbler.record(newPlay(1700000000), await request.json(), 10, 5);
          return new Response(null, { status: 204 });
        }
        alarm() { return this.scrobbler.alarm(); }
      }
      export default { fetch: (request, env) => env.OUTBOX.getByName("guild").fetch(request) };`,
  }));
  t.after(() => mf.dispose());
  const response = await mf.dispatchFetch("https://fixture.invalid", { method: "POST", body: JSON.stringify(track) });
  assert.equal(response.status, 204);
  assert.deepEqual(await submitted, { listen_type: "single", payload: [{ listened_at: 1700000000, track_metadata: track }] });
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
  for (const text of [inspect(secret, { showHidden: true }), inspect(scrobbler), JSON.stringify(secret), ...logs]) {
    for (const forbidden of [credential, ...Object.values(canary), JSON.stringify(track)]) {
      assert.equal(text.includes(forbidden), false);
    }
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
  await disabled.playingNow(track);
  assert.equal(await scrobbler.record(play, track, NaN, 5), false);
  assert.equal(await scrobbler.record(play, { ...track, track_name: "🎵".repeat(3_000) }, 10, 5), false);
  assert.equal(await scrobbler.record(play, { ...track, track_name: canary }, 10, 5), false);
  assert.equal(await scrobbler.record(play, { ...track, additional_info: { ...track.additional_info, artist_mbids: [canary.id] } }, 10, 5), false);
  assert.deepEqual(rows(), []);
  assert.deepEqual(requests, []);
});
