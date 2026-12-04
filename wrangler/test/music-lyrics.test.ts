import assert from "node:assert/strict";
import { test } from "node:test";
import {
  LYRICS_UNAVAILABLE, LyricsCache, lyricPage, lyricPages, lyricPreview, lyricsEnabled, MAX_LYRICS_PAGES, NO_LYRICS, playbackPosition,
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
  assert.deepEqual(await new LyricsCache({ ...env, TWO_MUSIC_LYRICS_ENABLED: undefined }).get(ID), { kind: "unavailable" });
  for (const NNTUNE_API_BASE of ["https://lrclib.net", "https://nntune.com.example.org", "https://nntune.com@lrclib.net"]) {
    assert.deepEqual(await new LyricsCache({ ...env, NNTUNE_API_BASE }).get(ID), { kind: "unavailable" });
  }
  const cache = new LyricsCache(env);
  assert.deepEqual(await cache.get("//lrclib.net"), { kind: "unavailable" });
  assert.equal(outbound.mock.callCount(), 0);
  assert.equal(lyricPreview(await cache.get(ID), 0), LYRICS_UNAVAILABLE);
  assert.equal(outbound.mock.callCount(), 1);
  const [url, init] = outbound.mock.calls[0]!.arguments;
  assert.equal(url.href, `https://nntune.com/v1/tracks/${ID}/lyrics`);
  assert.equal(init.redirect, "manual");
  assert.deepEqual(init.headers, { authorization: "Bearer ntk_fixture_only",
    "cf-access-client-id": "fixture-access-id", "cf-access-client-secret": "fixture-access-secret" });
});

test("fresh lyrics are reused and stale validators are revalidated once per track", async (t) => {
  const tags: (string | null)[] = [];
  const fetchLyrics = t.mock.method(globalThis, "fetch", async (_url: URL, init: RequestInit) => {
    const tag = new Headers(init.headers).get("if-none-match");
    tags.push(tag);
    if (tag) return new Response(null, { status: 304, headers: { "cache-control": "max-age=60" } });
    return Response.json(fixture, { headers: { etag: '"fixture"', "cache-control": "max-age=60", age: "60" } });
  });
  const cache = new LyricsCache(env);
  const first = await cache.get(ID);
  assert.equal(first.kind, "found");
  assert.deepEqual(await Promise.all([cache.get(ID), cache.get(ID)]), [first, first]);
  assert.deepEqual(await cache.get(ID), first);
  assert.deepEqual(tags, [null, '"fixture"']);
  assert.equal(fetchLyrics.mock.callCount(), 2);
});

test("no-store discards the body and ETag, and no-cache requires revalidation", async (t) => {
  const tags: (string | null)[] = [];
  t.mock.method(globalThis, "fetch", async (_url: URL, init: RequestInit) => {
    tags.push(new Headers(init.headers).get("if-none-match"));
    if (tags.length === 2) return new Response(null, { status: 304, headers: { "cache-control": "no-store" } });
    return Response.json(fixture, { headers: { etag: '"fixture"', "cache-control": "max-age=60, no-cache" } });
  });
  const cache = new LyricsCache(env);
  for (let i = 0; i < 3; i++) assert.equal((await cache.get(ID)).kind, "found");
  assert.deepEqual(tags, [null, '"fixture"', null]);
});

test("the 200-track cache evicts the least recently used result", async (t) => {
  const calls = t.mock.method(globalThis, "fetch", async () =>
    new Response(null, { status: 404, headers: { "cache-control": "max-age=60" } }));
  const cache = new LyricsCache(env);
  for (let i = 0; i < 200; i++) assert.equal((await cache.get(track(i))).kind, "none");
  await cache.get(track(0));
  await cache.get(track(200));
  await cache.get(track(0));
  assert.equal(calls.mock.callCount(), 201);
  await cache.get(track(1));
  assert.equal(calls.mock.callCount(), 202);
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
  const cache = new LyricsCache(env);
  for (let i = 0; i < 3; i++) assert.deepEqual(lyricPages(await cache.get(ID)), [NO_LYRICS]);
  for (let i = 0; i < 9; i++) assert.deepEqual(lyricPages(await cache.get(ID)), [LYRICS_UNAVAILABLE]);
});

test("synced previews follow position, and full pages preserve plain or synced-only text", async (t) => {
  const bodies = [fixture, { ...fixture, plain: null, source: undefined }, { ...fixture, synced: null },
    { ...fixture, synced: null, plain: "🎵".repeat(2_900) + "\n#<@123> *last*" }];
  t.mock.method(globalThis, "fetch", async () => Response.json(bodies.shift()));
  const cache = new LyricsCache(env);
  const synced = await cache.get(ID);
  assert.deepEqual(playbackPosition({ current: ID, position_ms: 999 }), { track: ID, positionMs: 999 });
  assert.equal(playbackPosition({ current: null, position_ms: null }), null);
  assert.throws(() => playbackPosition({ current: ID, position_ms: -1 }), /invalid playback position/);
  assert.equal(lyricPreview(synced, 999), "**Next** First line");
  assert.equal(lyricPreview(synced, 1000), "**Now** First line\n**Next** Second line");
  assert.equal(lyricPreview(synced, 3400), "**Now** Second line");
  assert.deepEqual(lyricPages(synced), [fixture.plain]);
  assert.deepEqual(lyricPages(await cache.get(ID)), ["First line\nSecond line"]);
  assert.equal(lyricPreview(await cache.get(ID), 0), "Opening\nSecond line\nThird line");
  const long = await cache.get(ID);
  const pages = lyricPages(long);
  assert.equal(pages.length, 2);
  assert.ok(pages.every((page) => page.length <= 4_000 && page.isWellFormed()));
  assert.equal(pages.join(""), "🎵".repeat(2_900) + "\n\\#\\<@123\\> \\*last\\*");
  assert.deepEqual(lyricPage(long, 3), { kind: "lyrics", description: pages[1], page: 2, pages: 2 });
  for (const requested of [0, NaN, 1.5]) {
    assert.deepEqual(lyricPage(long, requested), { kind: "lyrics", description: pages[0], page: 1, pages: 2 });
  }
  const largest = lyricPages({ kind: "found", synced: [], plain: "*".repeat(65_536) });
  assert.ok(largest.length <= MAX_LYRICS_PAGES);
  assert.equal(largest.join(""), "\\*".repeat(65_536));
});
