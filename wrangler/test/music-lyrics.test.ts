import assert from "node:assert/strict";
import { test } from "node:test";
import {
  fetchLyrics, fetchLyricsForDisplay, followLyrics, LYRICS_UNAVAILABLE, lyricPage, lyricPages, lyricsEnabled, lyricText, MAX_LYRICS_PAGES, NO_LYRICS, playbackPosition, syncedView,
} from "../src/music/lyrics.ts";

const track = (n: number) => `01234567-abcd-0000-0000-${String(n).padStart(12, "0")}`;
const ID = track(1);
const env = { NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture_only",
  NNTUNE_ACCESS_CLIENT_ID: "fixture-access-id", NNTUNE_ACCESS_CLIENT_SECRET: "fixture-access-secret",
  TWO_MUSIC_LYRICS_ENABLED: "1" };
// NNTune's 200 body as workers/api/src/lyrics.rs builds it.
const fixture = {
  trackId: ID, source: "lrclib", instrumental: false, synced: true,
  lines: [{ tMs: 3400, text: "Second line" }, { tMs: 1000, text: "First line" }],
  plain: "Opening\nSecond line\nThird line\nLast line",
};
const untimed = { ...fixture, synced: false, lines: [] };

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
  assert.equal(lyricText(await fetchLyrics(env, ID), 4_000), LYRICS_UNAVAILABLE);
  assert.equal(outbound.mock.callCount(), 1);
  const [url, init] = outbound.mock.calls[0]!.arguments;
  assert.equal(url.href, `https://nntune.com/v1/tracks/${ID}/lyrics`);
  assert.equal(init.redirect, "manual");
  assert.deepEqual(init.headers, { authorization: "Bearer ntk_fixture_only",
    "cf-access-client-id": "fixture-access-id", "cf-access-client-secret": "fixture-access-secret" });
});

test("the timed view holds while paused, follows seeks and stops when the track changes", async () => {
  const reads = [1_000, 1_000, 3_400, 0].map((positionMs) => ({ track: ID, positionMs, durationMs: 10_000 }));
  const edits: [string[], boolean][] = [];
  await followLyrics({ track: ID, positionMs: 0, durationMs: 10_000 }, async () => ({
    lyrics: { kind: "found", lines: [...fixture.lines].reverse(), plain: fixture.plain },
  }), async () => reads.shift() ?? { track: track(2), positionMs: 0, durationMs: 10_000 },
  async ({ parts }, initial) => (edits.push([parts, initial]), true), Date.now() + 5_000, 4_000, async () => {});
  // The second read (same line, same second) changes nothing; the bar alone is not re-edited within five seconds.
  assert.deepEqual(edits, [
    [["-# Synced lyrics\n## First line\n### Second line", `-# 0:01 ${"=".repeat(3)}${"-".repeat(31)} 0:10`], true],
    [["-# Synced lyrics\n-# First line\n## Second line", `-# 0:03 ${"=".repeat(12)}${"-".repeat(22)} 0:10`], false],
    [["-# Synced lyrics\n### First line\nSecond line", `-# 0:00 ${"-".repeat(34)} 0:10`], false],
    [["-# Synced lyrics", "Playback moved on. Open Synced lyrics again for the current song."], false]]);
});

test("each display fetches fresh lyrics even when NNTune sends cache headers", async (t) => {
  const replies = [Response.json(fixture, { headers: { etag: '"fixture"', "cache-control": "max-age=600" } }),
    Response.json({ error: "lyrics_removed" }, { status: 404 })];
  const outbound = t.mock.method(globalThis, "fetch", async (_url: URL, _init: RequestInit) => replies.shift()!);
  assert.equal((await fetchLyrics(env, ID)).kind, "found");
  assert.equal((await fetchLyrics(env, ID)).kind, "none");
  assert.equal(outbound.mock.callCount(), 2);
  for (const { arguments: [, init] } of outbound.mock.calls) {
    assert.equal(init.cache, "no-store");
    assert.equal(new Headers(init.headers).get("if-none-match"), null);
  }
});

test("a synced view revalidates once per minute and stops editing when lyrics are removed", async (t) => {
  const start = Date.parse("2026-12-05T00:00:00Z");
  let now = start;
  t.mock.method(Date, "now", () => now);
  const cases: { name: string; headers: HeadersInit; validator: string | null }[] = [
    { name: "fresh", headers: { etag: '"fixture"', "cache-control": "private, max-age=86400" }, validator: '"fixture"' },
    { name: "stale", headers: { etag: '"fixture"', "cache-control": "private, max-age=86400", age: "86400" }, validator: '"fixture"' },
    { name: "missing", headers: {}, validator: null },
    { name: "weak", headers: { etag: 'W/"fixture"' }, validator: null },
    { name: "malformed", headers: { etag: '*' }, validator: null },
    { name: "no-store", headers: { etag: '"fixture"', "cache-control": "no-store" }, validator: null },
    { name: "vary wildcard", headers: { etag: '"fixture"', vary: "*" }, validator: null },
  ];
  for (const { name, headers, validator } of cases) {
    now = start;
    const replies = [Response.json(fixture, { headers }),
      validator
        ? new Response(null, { status: 304, headers: { "cache-control": "private, no-cache" } })
        : Response.json(fixture, { headers }),
      Response.json({ error: "lyrics_removed" }, { status: 404 }),
    ];
    const calls: [number, string | null, RequestCache | undefined][] = [];
    const outbound = t.mock.method(globalThis, "fetch", async (_url: URL, init: RequestInit) => {
      calls.push([now - start, new Headers(init.headers).get("if-none-match"), init.cache]);
      return replies.shift()!;
    });
    const current = { track: ID, positionMs: 1_000, durationMs: null };
    const edits: [number, string[], boolean][] = [];
    await followLyrics(current, (id) => fetchLyricsForDisplay(env, id), async () => {
      assert.ok(replies.length, "the takedown ends playback polling");
      return { ...current, positionMs: now < start + 120_000 ? 1_000 : 3_400 };
    }, async ({ parts }, initial) => (edits.push([now - start, parts, initial]), true),
    start + 180_000, 4_000, async (ms) => { now += ms; });
    assert.deepEqual(calls, [[0, null, "no-store"], [60_000, validator, "no-store"], [120_000, validator, "no-store"]], name);
    assert.deepEqual(edits, [[0, ["-# Synced lyrics\n## First line\n### Second line"], true], [120_000, ["-# Synced lyrics", NO_LYRICS], false]], name);
    assert.equal(now - start, 120_000, name);
    outbound.mock.restore();
  }
});

test("a track change during a plain load or timed refresh never displays those lyrics", async () => {
  const lyrics = { kind: "found" as const, lines: fixture.lines, plain: fixture.plain };
  for (const timed of [false, true]) {
    const initial = { track: ID, positionMs: 1_000, durationMs: null };
    let current = initial;
    const moved = () => { current = { ...initial, track: track(2) }; return { lyrics }; };
    const edits: string[][] = [];
    await followLyrics(initial, async () => timed ? { lyrics, refresh: { after: 0, read: async () => moved() } }
      : { lyrics: { ...moved().lyrics, lines: [] } }, async () => current,
    async ({ parts }) => (edits.push(parts), true), Date.now() + 5_000, 4_000, async () => {});
    assert.equal(edits.length, timed ? 2 : 1);
    assert.match(edits.at(-1)!.at(-1)!, /^Playback moved on/);
  }
});

test("a playback read that crosses the view deadline cannot start a refresh", async (t) => {
  const start = Date.parse("2026-12-05T00:00:00Z");
  const until = start + 60_000;
  let now = start;
  t.mock.method(Date, "now", () => now);
  const outbound = t.mock.method(globalThis, "fetch", async () =>
    Response.json(fixture, { headers: { etag: '"fixture"' } }));
  const current = { track: ID, positionMs: 1_000, durationMs: null };
  const edits: string[][] = [];
  await followLyrics(current, (id) => fetchLyricsForDisplay(env, id), async () => {
    if (edits.length) now = until;
    return current;
  }, async ({ parts }) => (edits.push(parts), true), until, 4_000, async (ms) => { now += ms; });
  assert.equal(outbound.mock.callCount(), 1);
  assert.deepEqual(edits, [["-# Synced lyrics\n## First line\n### Second line"]]);
});

test("a 304 can disable conditional refresh without losing the revalidated lyrics", async (t) => {
  const replies = [
    Response.json(fixture, { headers: { etag: '"fixture"' } }),
    new Response(null, { status: 304, headers: { "cache-control": "no-store" } }),
    Response.json({ error: "lyrics_removed" }, { status: 404 }),
  ];
  const outbound = t.mock.method(globalThis, "fetch", async (_url: URL, _init: RequestInit) => replies.shift()!);
  const initial = await fetchLyricsForDisplay(env, ID);
  const confirmed = await initial.refresh!.read();
  assert.equal(confirmed.lyrics.kind, "found");
  assert.deepEqual(confirmed.lyrics, initial.lyrics);
  assert.equal((await confirmed.refresh!.read()).lyrics.kind, "none");
  assert.deepEqual(outbound.mock.calls.map(({ arguments: [, init] }) => new Headers(init.headers).get("if-none-match")),
    [null, '"fixture"', null]);
});

test("429 delays further requests for the binding until Retry-After expires", async (t) => {
  let now = Date.parse("2026-12-05T00:00:00Z");
  t.mock.method(Date, "now", () => now);
  const outbound = t.mock.method(globalThis, "fetch", async () => new Response(null, { status: 429 }));
  for (const header of ["12", new Date(now + 12_000).toUTCString()]) {
    const binding = { ...env };
    outbound.mock.mockImplementationOnce(async () => new Response(null, { status: 429, headers: { "retry-after": header } }));
    const before = outbound.mock.callCount();
    assert.equal(lyricText(await fetchLyrics(binding, ID), 4_000), LYRICS_UNAVAILABLE);
    const start = now;
    now += 11_999;
    assert.equal((await fetchLyrics(binding, track(2))).kind, "unavailable");
    assert.equal(outbound.mock.callCount(), before + 1);
    now = start + 12_000;
    assert.equal((await fetchLyrics(binding, track(2))).kind, "unavailable");
    assert.equal(outbound.mock.callCount(), before + 2);
    now = start;
  }
});

test("missing and instrumental lyrics differ from HTTP and contract failures", async (t) => {
  const warn = t.mock.method(console, "warn", () => {});
  const responses = [
    Response.json({ error: "lyrics_not_found" }, { status: 404 }),
    Response.json({ error: "lyrics_removed" }, { status: 404 }),
    Response.json({ ...fixture, instrumental: true }),
    Response.json({ ...untimed, plain: null }),
    Response.json({ error: "lyrics_disabled" }, { status: 404 }),
    new Response(null, { status: 429 }),
    new Response(null, { status: 503 }),
    new Response(null, { status: 304 }),
    Response.json({ error: "unknown_route" }, { status: 404 }),
    Response.json({ ...fixture, trackId: track(999) }),
    Response.json({ ...fixture, source: "other" }),
    Response.json({ ...fixture, source: undefined }),
    Response.json({ ...fixture, lines: null }),
    Response.json({ ...fixture, lines: [{ tMs: -1, text: "Invalid" }] }),
    Response.json({ ...fixture, plain: "x".repeat(65_536) }),
    new Response("{"),
  ];
  t.mock.method(globalThis, "fetch", async () => responses.shift() ?? Promise.reject(Error("transport")));
  for (let i = 0; i < 4; i++) assert.deepEqual(lyricPages(await fetchLyrics(env, ID)), [NO_LYRICS]);
  for (let i = 0; i < 13; i++) assert.deepEqual(lyricPages(await fetchLyrics(env, ID)), [LYRICS_UNAVAILABLE]);
  assert.deepEqual(warn.mock.calls.map(({ arguments: args }) => args), [
    ["music_lyrics_disabled"], ["music_lyrics_http_error", 503], ["music_lyrics_http_error", 304],
    ...Array(9).fill(["music_lyrics_response_unavailable"]),
  ]);
});

test("synced previews follow position, and full pages preserve plain or synced-only text", async (t) => {
  const bodies = [fixture, { ...fixture, plain: null }, untimed,
    { ...untimed, plain: "🎵".repeat(1_200) + "\n#<@123> *last*" }];
  t.mock.method(globalThis, "fetch", async () => Response.json(bodies.shift()));
  const synced = await fetchLyrics(env, ID.toUpperCase());
  assert.deepEqual(playbackPosition({ current: ID.toUpperCase(), position_ms: 999 }), { track: ID, positionMs: 999, durationMs: null });
  assert.equal(playbackPosition({ current: ID, position_ms: 999, duration_ms: 354_000 })?.durationMs, 354_000);
  assert.throws(() => playbackPosition({ current: ID, position_ms: 999, duration_ms: 0 }), /invalid playback position/);
  assert.equal(playbackPosition({ current: null, position_ms: null }), null);
  assert.throws(() => playbackPosition({ current: ID, position_ms: -1 }), /invalid playback position/);
  const window = (position: number) => syncedView(synced, position, null, 4_000).parts[0];
  assert.equal(window(999), "-# Synced lyrics\n### First line\nSecond line");
  assert.equal(window(1000), "-# Synced lyrics\n## First line\n### Second line");
  assert.equal(window(3400), "-# Synced lyrics\n-# First line\n## Second line");
  // The bar is 34 cells, rounded to the nearest, and the length gains hours from 1:00:00 (Euphony's 5:29 of 5:54 shows 32 filled).
  assert.deepEqual(syncedView(synced, 329_000, 354_000, 4_000).parts[1], `-# 5:29 ${"=".repeat(32)}-- 5:54`);
  assert.deepEqual(syncedView(synced, 0, 354_000, 4_000).parts[1], `-# 0:00 ${"-".repeat(34)} 5:54`);
  assert.deepEqual(syncedView(synced, 9_999_999, 3_725_000, 4_000).parts[1], `-# 1:02:05 ${"=".repeat(34)} 1:02:05`);
  assert.deepEqual(lyricPages(synced), [fixture.plain]);
  assert.deepEqual(lyricPages(await fetchLyrics(env, ID)), ["First line\nSecond line"]);
  // Without timed lines the synced view is the full text, with the seek buttons like Lyrics.
  assert.deepEqual(syncedView(await fetchLyrics(env, ID), 0, 354_000, 4_000), { parts: ["-# Lyrics:", "Opening\nSecond line\nThird line\nLast line"], seek: true });
  const long = await fetchLyrics(env, ID);
  const pages = lyricPages(long);
  assert.equal(pages.length, 2);
  assert.ok(pages.every((page) => page.length <= 1_600 && page.isWellFormed()));
  assert.equal(pages.join(""), "🎵".repeat(1_200) + "\n\\#\\<@123\\> \\*last\\*");
  assert.deepEqual(lyricPage(long, 3), { kind: "lyrics", description: pages[1], page: 2, pages: 2 });
  for (const requested of [0, NaN, 1.5]) {
    assert.deepEqual(lyricPage(long, requested), { kind: "lyrics", description: pages[0], page: 1, pages: 2 });
  }
  const largest = lyricPages({ kind: "found", lines: [], plain: "*".repeat(65_536) });
  assert.ok(largest.length <= MAX_LYRICS_PAGES);
  assert.equal(largest.join(""), "\\*".repeat(65_536));
});
