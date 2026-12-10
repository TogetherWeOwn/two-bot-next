import assert from "node:assert/strict";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { test } from "node:test";
import { build } from "esbuild";
import { Miniflare, convertV4MiniflareOptions } from "miniflare";

const key = Buffer.alloc(32, 0xab);
const origin = "https://api.nntune.com";
const track = { mbid: "0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0", title: "Song", artist_mbid: "11111111-2222-4333-8444-555555555555", artist: "Artist",
  release_mbid: "66666666-7777-4888-8999-aaaaaaaaaaaa", release: "Album", year: 2020, duration_ms: 1000, art_url: null, available: false };

function signed(target: string, body: string) {
  const nonce = randomBytes(16);
  const time = Math.floor(Date.now() / 1000);
  const number = (value: number) => {
    const bytes = Buffer.alloc(8);
    bytes.writeBigUInt64BE(BigInt(value));
    return bytes;
  };
  const mac = createHmac("sha256", key).update("two-music-control-v1").update(Buffer.from([1]));
  for (const field of ["POST", target]) mac.update(number(Buffer.byteLength(field))).update(field);
  mac.update(createHash("sha256").update(body).digest()).update(number(time)).update(nonce);
  return { method: "POST", body, headers: {
    "x-music-timestamp": String(time), "x-music-nonce": nonce.toString("hex"), "x-music-signature": mac.digest("hex"),
  } };
}

test("search is live and marks playable tracks, falls back to the index only on an outage, and requests map to plain statuses", { timeout: 45_000 }, async (t) => {
  const entry = new URL("../src/music/index.ts", import.meta.url).pathname;
  const bundle = await build({
    stdin: { resolveDir: new URL(".", import.meta.url).pathname, contents: `
      import { Catalogue, MusicControl } from ${JSON.stringify(entry)};
      export { Catalogue };
      export default { fetch: (request, env, ctx) => new MusicControl(ctx, env).fetch(request) };`,
    },
    bundle: true, write: false, format: "esm", platform: "neutral", external: ["cloudflare:workers"],
  });
  const seen: { url: URL; method: string; body: string; authorization: string | null }[] = [];
  let answer: () => Response | Promise<Response> = () => new Response(null, { status: 503 });
  const mf = new Miniflare(convertV4MiniflareOptions({
    modules: true, script: bundle.outputFiles[0]!.text, compatibilityDate: "2026-09-29",
    durableObjects: { CATALOGUE: { className: "Catalogue", useSQLite: true } },
    bindings: { MUSIC_CONTROL_HMAC: key.toString("hex"), NNTUNE_API_BASE: origin, NNTUNE_API_KEY: "ntk_fixture_only" },
    outboundService: async (request: Request) => {
      const url = new URL(request.url);
      seen.push({ url, method: request.method, body: await request.text(), authorization: request.headers.get("authorization") });
      return url.pathname === "/v1/search" || url.pathname === "/v1/track-requests" ? answer() : new Response(null, { status: 503 });
    },
  }));
  t.after(() => mf.dispose());
  const send = (path: string, body: object) =>
    mf.dispatchFetch(`https://worker${path}`, signed(path, JSON.stringify({ ...body, expires_at_ms: Date.now() + 5_000 })));
  const search = (q: string) => send("/internal/search", { q });
  const request = (mbid: string) => send("/internal/request", { mbid });
  const live = (...tracks: object[]) => { answer = () => Response.json({ query: "x", artists: [], albums: [], tracks }); };
  const searches = () => seen.filter(({ url }) => url.pathname === "/v1/search");

  live(track, { ...track, mbid: "22222222-3333-4444-8555-666666666666", title: "Other", available: true }, { ...track, mbid: "bad" });
  const found = await search("  night rain ");
  assert.equal(found.status, 200);
  assert.deepEqual(await found.json(), [
    { mbid: track.mbid, title: "Song", artist: "Artist", release: "Album", available: false, duration_ms: 1000 },
    { mbid: "22222222-3333-4444-8555-666666666666", title: "Other", artist: "Artist", release: "Album", available: true, duration_ms: 1000 },
  ]);
  assert.equal(searches().at(-1)!.url.href, `${origin}/v1/search?q=night+rain&type=track&limit=25`);
  assert.equal(searches().at(-1)!.authorization, "Bearer ntk_fixture_only");

  // NNTune accepts 2 to 100 characters: a single character asks nothing, a long query is cut.
  const before = searches().length;
  assert.deepEqual(await (await search("a")).json(), []);
  assert.equal(searches().length, before);
  await search("語".repeat(120));
  assert.equal(searches().at(-1)!.url.searchParams.get("q"), "語".repeat(100));

  // Only an outage falls back to the local index, which is still warming here; a refusal does not.
  for (const status of [429, 500, 503]) {
    answer = () => new Response(null, { status });
    const fallback = await search("rain");
    assert.equal(fallback.status, 503, String(status));
  }
  answer = () => { throw new TypeError("Network connection lost."); };
  assert.equal((await search("rain")).status, 503);
  answer = () => new Response(JSON.stringify({ error: "bad_request" }), { status: 400 });
  assert.equal((await search("rain")).status, 502);

  // A request names the recording only and maps NNTune's answer to the bot's statuses.
  answer = () => Response.json({ id: "r1", outcome: "created", kind: "recording", mbid: track.mbid, title: "Song", artist_name: "Artist" }, { status: 201 });
  const created = await request(track.mbid.toUpperCase());
  assert.equal(created.status, 200);
  assert.deepEqual(await created.json(), { outcome: "created", title: "Song", artist: "Artist" });
  const sent = seen.findLast(({ url }) => url.pathname === "/v1/track-requests")!;
  assert.equal(sent.method, "POST");
  assert.equal(sent.body, JSON.stringify({ kind: "recording", mbid: track.mbid }));
  for (const [upstream, expected] of [[402, 402], [403, 403], [409, 409], [500, 502], [429, 502]] as const) {
    answer = () => new Response(JSON.stringify({ error: "x" }), { status: upstream });
    assert.equal((await request(track.mbid)).status, expected, String(upstream));
  }
  for (const body of [{ mbid: "not-an-id" }, { mbid: track.mbid, kind: "release" }, {}]) {
    assert.equal((await send("/internal/request", body)).status, 400);
  }
  const stale = signed("/internal/request", JSON.stringify({ mbid: track.mbid, expires_at_ms: Date.now() - 1 }));
  assert.equal((await mf.dispatchFetch("https://worker/internal/request", stale)).status, 408);
  assert.equal((await mf.dispatchFetch("https://worker/internal/request", { method: "POST", body: "{}" })).status, 401);
  const replay = signed("/internal/request", JSON.stringify({ mbid: track.mbid, expires_at_ms: Date.now() + 5_000 }));
  assert.equal((await mf.dispatchFetch("https://worker/internal/request", replay)).status, 502);
  assert.equal((await mf.dispatchFetch("https://worker/internal/request", replay)).status, 401);
});
