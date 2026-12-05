import assert from "node:assert/strict";
import { test } from "node:test";
import {
  fetchLyrics, followLyrics, LYRICS_UNAVAILABLE, lyricPage, lyricPages, lyricPreview, lyricsEnabled, MAX_LYRICS_PAGES, NO_LYRICS, playbackPosition,
} from "../src/music/lyrics.ts";

const track = (n: number) => `01234567-abcd-0000-0000-${String(n).padStart(12, "0")}`;
const ID = track(1);
const env = { NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture_only",
  NNTUNE_ACCESS_CLIENT_ID: "fixture-access-id", NNTUNE_ACCESS_CLIENT_SECRET: "fixture-access-secret",
  TWO_MUSIC_LYRICS_ENABLED: "1" };
const fixture = {
  track_id: ID, synced: [{ t_ms: 3400, text: "Second line" }, { t_ms: 1000, text: "First line" }],
  plain: "Opening\nSecond line\nThird line\nLast line", instrumental: false, source: "LRCLIB",
  fetched_at: "2026-12-04T23:30:00Z",
};

test("lyrics accept only a recording ID on the configured NNTune origin and never follow a redirect", async (t) => {
  const outbound = t.mock.method(globalThis, "fetch", async (_url: URL, _init: RequestInit) =>
    new Response(null, { status: 302, headers: { location: "https://lrclib.net/api/get" } }));
  assert.equal(lyricsEnabled({}), false);
  assert.equal(lyricsEnabled({ TWO_MUSIC_LYRICS_ENABLED: "true" }), false);
  assert.equal(lyricsEnabled({ TWO_MUSIC_LYRICS_ENABLED: "1" }), true);
  assert.deepEqual(await fetchLyrics({ ...env, TWO_MUSIC_LYRICS_ENABLED: undefined }, ID), { kind: "unavailable" });
  for (const NNTUNE_API_BASE of ["https://lrclib.net", "https://nntune.com.example.org", "https://nntune.com@lrclib.net"]) {
    assert.deepEqual(await fetchLyrics({ ...env, NNTUNE_API_BASE }, ID), { kind: "unavailable" });
  }
  assert.deepEqual(await fetchLyrics(env, "//lrclib.net"), { kind: "unavailable" });
  assert.equal(outbound.mock.callCount(), 0);
  assert.equal(lyricPreview(await fetchLyrics(env, ID), 0), LYRICS_UNAVAILABLE);
  assert.equal(outbound.mock.callCount(), 1);
  const [url, init] = outbound.mock.calls[0]!.arguments;
  assert.equal(url.href, `https://nntune.com/v1/tracks/${ID}/lyrics`);
  assert.equal(init.redirect, "manual");
  assert.deepEqual(init.headers, { authorization: "Bearer ntk_fixture_only",
    "cf-access-client-id": "fixture-access-id", "cf-access-client-secret": "fixture-access-secret" });
});

test("the timed view holds while paused, follows seeks and stops when the track changes", async () => {
  const reads = [1_000, 1_000, 3_400, 0].map((positionMs) => ({ track: ID, positionMs }));
  const edits: [string, boolean][] = [];
  await followLyrics({ track: ID, positionMs: 0 }, async () => ({
    kind: "found", synced: [...fixture.synced].reverse(), plain: fixture.plain,
  }), async () => reads.shift() ?? { track: track(2), positionMs: 0 },
  async (text, initial) => (edits.push([text, initial]), true), Date.now() + 5_000, async () => {});
  assert.deepEqual(edits, [["**Now** First line\n**Next** Second line", true], ["**Now** Second line", false],
    ["**Next** First line", false], ["Playback moved on. Press Lyrics on the card for the current song.", false]]);
});

test("each display fetches fresh lyrics even when NNTune sends cache headers", async (t) => {
  const replies = [Response.json(fixture, { headers: { etag: '"fixture"', "cache-control": "max-age=600" } }),
    new Response(null, { status: 404 })];
  const outbound = t.mock.method(globalThis, "fetch", async (_url: URL, _init: RequestInit) => replies.shift()!);
  assert.equal((await fetchLyrics(env, ID)).kind, "found");
  assert.equal((await fetchLyrics(env, ID)).kind, "none");
  assert.equal(outbound.mock.callCount(), 2);
  for (const { arguments: [, init] } of outbound.mock.calls) {
    assert.equal(init.cache, "no-store");
    assert.equal(new Headers(init.headers).get("if-none-match"), null);
  }
});

test("missing and instrumental lyrics differ from HTTP and contract failures", async (t) => {
  const responses = [
    new Response(null, { status: 404 }),
    Response.json({ ...fixture, instrumental: true }),
    Response.json({ ...fixture, synced: [], plain: null }),
    new Response(null, { status: 429 }),
    new Response(null, { status: 503 }),
    new Response(null, { status: 304 }),
    Response.json({ ...fixture, track_id: track(999) }),
    Response.json({ ...fixture, source: "other" }),
    Response.json({ ...fixture, synced: [{ t_ms: -1, text: "Invalid" }] }),
    Response.json({ ...fixture, plain: "x".repeat(65_536) }),
    new Response("{"),
  ];
  t.mock.method(globalThis, "fetch", async () => responses.shift() ?? Promise.reject(Error("transport")));
  for (let i = 0; i < 3; i++) assert.deepEqual(lyricPages(await fetchLyrics(env, ID)), [NO_LYRICS]);
  for (let i = 0; i < 9; i++) assert.deepEqual(lyricPages(await fetchLyrics(env, ID)), [LYRICS_UNAVAILABLE]);
});

test("synced previews follow position, and full pages preserve plain or synced-only text", async (t) => {
  const bodies = [fixture, { ...fixture, plain: null, source: undefined }, { ...fixture, synced: null },
    { ...fixture, synced: null, plain: "🎵".repeat(1_200) + "\n#<@123> *last*" }];
  t.mock.method(globalThis, "fetch", async () => Response.json(bodies.shift()));
  const synced = await fetchLyrics(env, ID);
  assert.deepEqual(playbackPosition({ current: ID, position_ms: 999 }), { track: ID, positionMs: 999 });
  assert.equal(playbackPosition({ current: null, position_ms: null }), null);
  assert.throws(() => playbackPosition({ current: ID, position_ms: -1 }), /invalid playback position/);
  assert.equal(lyricPreview(synced, 999), "**Next** First line");
  assert.equal(lyricPreview(synced, 1000), "**Now** First line\n**Next** Second line");
  assert.equal(lyricPreview(synced, 3400), "**Now** Second line");
  assert.deepEqual(lyricPages(synced), [fixture.plain]);
  assert.deepEqual(lyricPages(await fetchLyrics(env, ID)), ["First line\nSecond line"]);
  assert.equal(lyricPreview(await fetchLyrics(env, ID), 0), "Opening\nSecond line\nThird line");
  const long = await fetchLyrics(env, ID);
  const pages = lyricPages(long);
  assert.equal(pages.length, 2);
  assert.ok(pages.every((page) => page.length <= 1_600 && page.isWellFormed()));
  assert.equal(pages.join(""), "🎵".repeat(1_200) + "\n\\#\\<@123\\> \\*last\\*");
  assert.deepEqual(lyricPage(long, 3), { kind: "lyrics", description: pages[1], page: 2, pages: 2 });
  for (const requested of [0, NaN, 1.5]) {
    assert.deepEqual(lyricPage(long, requested), { kind: "lyrics", description: pages[0], page: 1, pages: 2 });
  }
  const largest = lyricPages({ kind: "found", synced: [], plain: "*".repeat(65_536) });
  assert.ok(largest.length <= MAX_LYRICS_PAGES);
  assert.equal(largest.join(""), "\\*".repeat(65_536));
});
