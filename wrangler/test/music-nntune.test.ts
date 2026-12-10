import assert from "node:assert/strict";
import { test } from "node:test";
import { listRequests, nntuneApi, nntuneContainerEnv, nntunePlaybackSession, requestTrack, searchTracks } from "../src/music/nntune.ts";

const pair = { NNTUNE_ACCESS_CLIENT_ID: "access-id.fixture", NNTUNE_ACCESS_CLIENT_SECRET: "access-secret-fixture" };
const full = {
  NNTUNE_API_BASE: "https://nntune.com", NNTUNE_API_KEY: "ntk_fixture_only",
  NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com", ...pair,
};

test("NNTune API calls carry the ntk_ key and, when set, the whole Access pair", () => {
  const { base, headers } = nntuneApi(full);
  assert.equal(base.href, "https://nntune.com/");
  assert.deepEqual(headers, {
    authorization: "Bearer ntk_fixture_only",
    "cf-access-client-id": "access-id.fixture", "cf-access-client-secret": "access-secret-fixture",
  });
  const { NNTUNE_ACCESS_CLIENT_ID: _, NNTUNE_ACCESS_CLIENT_SECRET: __, ...bare } = full;
  assert.deepEqual(nntuneApi(bare).headers, { authorization: "Bearer ntk_fixture_only" });
  for (const broken of [
    { ...full, NNTUNE_ACCESS_CLIENT_SECRET: undefined },
    { ...full, NNTUNE_ACCESS_CLIENT_ID: "" },
    { ...full, NNTUNE_ACCESS_CLIENT_SECRET: "   " },
    { ...full, NNTUNE_ACCESS_CLIENT_SECRET: "secret with space" },
    { ...full, NNTUNE_API_KEY: "ntk_" },
    { ...full, NNTUNE_API_KEY: "ntk_ fixture" },
    { ...full, NNTUNE_API_KEY: "ntk_fixture\n" },
    { ...full, NNTUNE_API_KEY: undefined },
    { ...full, NNTUNE_API_KEY: "sk_wrong_prefix" },
    { ...full, NNTUNE_API_BASE: undefined },
    { ...full, NNTUNE_API_BASE: "http://nntune.com" },
    { ...full, NNTUNE_API_BASE: "https://nntune.com:8443" },
    { ...full, NNTUNE_API_BASE: "https://nntune.com/v1" },
    { ...full, NNTUNE_API_BASE: "https://evil-nntune.com" },
    { ...full, NNTUNE_API_BASE: "https://nntune.com.evil.example" },
  ]) assert.throws(() => nntuneApi(broken), /invalid NNTune configuration|Invalid URL/, JSON.stringify(broken));
});

test("a playback container gets the complete NNTune configuration or none of it", () => {
  assert.deepEqual(nntuneContainerEnv(full), full);
  const { NNTUNE_ACCESS_CLIENT_ID: _, NNTUNE_ACCESS_CLIENT_SECRET: __, ...bare } = full;
  assert.deepEqual(nntuneContainerEnv(bare), bare);
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com/play" }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_STREAM_ORIGIN: undefined }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_ACCESS_CLIENT_SECRET: undefined }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_API_KEY: undefined }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_API_KEY: "ntk_" }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_ACCESS_CLIENT_SECRET: "   " }), {});
  assert.deepEqual(nntuneContainerEnv({ ...full, NNTUNE_ACCESS_CLIENT_ID: "", NNTUNE_ACCESS_CLIENT_SECRET: "" }), {});
  assert.deepEqual(nntuneContainerEnv({}), {});
});

test("the NNTune session is stable and scoped to the app, guild and service key", async () => {
  const app = "123456789012345678";
  const guild = "234567890123456789";
  const tag = await nntunePlaybackSession("ntk_fixture_only", app, guild);
  assert.match(tag, /^[0-9a-f]{32}$/);
  assert.equal(tag, await nntunePlaybackSession("ntk_fixture_only", app, guild));
  assert.notEqual(tag, await nntunePlaybackSession("ntk_fixture_only", "123456789012345679", guild));
  assert.notEqual(tag, await nntunePlaybackSession("ntk_fixture_only", app, "234567890123456780"));
  assert.notEqual(tag, await nntunePlaybackSession("ntk_fixture_other", app, guild));
});

const track = { mbid: "0B1C2D3E-4F50-6172-8394-A5B6C7D8E9F0", title: "Song", artist_mbid: "11111111-2222-4333-8444-555555555555", artist: "Artist",
  release_mbid: "66666666-7777-4888-8999-aaaaaaaaaaaa", release: "Album", year: 2020, duration_ms: 1000, art_url: null, available: false };

test("search asks NNTune for tracks, keeps each playable flag and drops malformed rows", async (t) => {
  const reply = (status: number, body?: unknown) => new Response(body === undefined ? null : JSON.stringify(body), { status });
  const outbound = t.mock.method(globalThis, "fetch", async (_url: URL, _init: RequestInit) =>
    reply(200, { query: "song", artists: [], albums: [], tracks: [track, { ...track, mbid: "x" }, { ...track, available: "yes" }, { ...track, available: true, release: null }] }));
  assert.deepEqual(await searchTracks(full, "song & more", 1_000), { status: "ok", tracks: [
    { mbid: track.mbid.toLowerCase(), title: "Song", artist: "Artist", release: "Album", available: false, duration_ms: 1000 },
    { mbid: track.mbid.toLowerCase(), title: "Song", artist: "Artist", release: "", available: true, duration_ms: 1000 },
  ] });
  const [url, init] = outbound.mock.calls[0]!.arguments;
  assert.equal(url.href, "https://nntune.com/v1/search?q=song+%26+more&type=track&limit=25");
  assert.equal(init.method, "GET");
  assert.equal(init.redirect, "manual");
  assert.equal((init.headers as Record<string, string>).authorization, "Bearer ntk_fixture_only");

  for (const status of [429, 500, 503]) {
    outbound.mock.mockImplementationOnce(async () => reply(status));
    assert.deepEqual(await searchTracks(full, "song", 1_000), { status: "transient" }, String(status));
  }
  outbound.mock.mockImplementationOnce(async () => { throw new TypeError("Network connection lost."); });
  assert.deepEqual(await searchTracks(full, "song", 1_000), { status: "transient" });
  assert.deepEqual(await searchTracks({ ...full, NNTUNE_API_KEY: undefined }, "song", 1_000), { status: "transient" });
  for (const response of [reply(400, { error: "bad_request" }), reply(401), reply(302), reply(200, { tracks: "none" }), reply(200, "not an object")]) {
    outbound.mock.mockImplementationOnce(async () => response);
    assert.deepEqual(await searchTracks(full, "song", 1_000), { status: "refused" });
  }
});

test("search carries a track's full artist credit, length and explicit flag and ignores values it cannot trust", async (t) => {
  const rows = [{ ...track, explicit: true, artist_credit: "Artist & Guest" }, { ...track, explicit: "yes", duration_ms: 0 }, { ...track, explicit: false, duration_ms: 1.5 }, { ...track, duration_ms: null }];
  t.mock.method(globalThis, "fetch", async () => new Response(JSON.stringify({ tracks: rows }), { status: 200 }));
  const result = await searchTracks(full, "song", 1_000);
  assert.deepEqual(result.status === "ok" && result.tracks.map(({ artist, duration_ms, explicit }) => ({ artist, duration_ms, explicit })), [
    { artist: "Artist & Guest", duration_ms: 1000, explicit: true }, { artist: "Artist", duration_ms: undefined, explicit: undefined },
    { artist: "Artist", duration_ms: undefined, explicit: undefined }, { artist: "Artist", duration_ms: undefined, explicit: undefined },
  ]);
});

test("a track request sends only kind and mbid and names every outcome and refusal", async (t) => {
  const reply = (status: number, body?: unknown) => new Response(body === undefined ? null : JSON.stringify(body), { status });
  const created = { id: "r1", outcome: "created", kind: "recording", mbid: track.mbid, title: "Song", artist_name: "Artist" };
  const outbound = t.mock.method(globalThis, "fetch", async (_url: URL, _init: RequestInit) => reply(201, created));
  assert.deepEqual(await requestTrack(full, "recording", track.mbid), { status: "ok", outcome: "created", title: "Song", artist_name: "Artist" });
  const [url, init] = outbound.mock.calls[0]!.arguments;
  assert.equal(url.href, "https://nntune.com/v1/track-requests");
  assert.equal(init.method, "POST");
  assert.equal(init.body, JSON.stringify({ kind: "recording", mbid: track.mbid }));
  assert.equal((init.headers as Record<string, string>)["content-type"], "application/json");
  assert.equal(init.redirect, "manual");

  for (const outcome of ["joined", "already_requested"]) {
    outbound.mock.mockImplementationOnce(async () => reply(200, { ...created, outcome }));
    assert.deepEqual(await requestTrack(full, "recording", track.mbid), { status: "ok", outcome, title: "Song", artist_name: "Artist" });
  }
  for (const [status, expected] of [[402, "plan_limit"], [403, "forbidden"], [409, "conflict"], [500, "unavailable"], [429, "unavailable"]] as const) {
    outbound.mock.mockImplementationOnce(async () => reply(status, { error: "x" }));
    assert.deepEqual(await requestTrack(full, "recording", track.mbid), { status: expected }, String(status));
  }
  for (const body of [{ ...created, outcome: "queued" }, { ...created, title: 5 }, "nope"]) {
    outbound.mock.mockImplementationOnce(async () => reply(200, body));
    assert.deepEqual(await requestTrack(full, "recording", track.mbid), { status: "unavailable" });
  }
  outbound.mock.mockImplementationOnce(async () => { throw new TypeError("Network connection lost."); });
  assert.deepEqual(await requestTrack(full, "recording", track.mbid), { status: "unavailable" });
});

test("listing requests returns the key owner's requests and ignores malformed rows", async (t) => {
  const row = { id: "r1", kind: "recording", mbid: track.mbid, title: "Song", artist_name: "Artist", status: "open",
    created_at: "2026-12-07T00:00:00Z", resolved_at: null, supporters: 2, progress: "queued" };
  const outbound = t.mock.method(globalThis, "fetch", async (_url: URL, _init: RequestInit) =>
    new Response(JSON.stringify({ eligible: true, quota: { used: 1 }, requests: [row, { ...row, progress: "later" }], session_binding: null })));
  assert.deepEqual(await listRequests(full), { status: "ok", eligible: true, quota: { used: 1 }, requests: [row] });
  assert.equal(outbound.mock.calls[0]!.arguments[0].href, "https://nntune.com/v1/me/track-requests");
  assert.equal(outbound.mock.calls[0]!.arguments[1].method, "GET");
  outbound.mock.mockImplementationOnce(async () => new Response(null, { status: 403 }));
  assert.deepEqual(await listRequests(full), { status: "unavailable" });
});
