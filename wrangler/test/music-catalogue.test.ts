import assert from "node:assert/strict";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { build } from "esbuild";
import { Miniflare, convertV4MiniflareOptions } from "miniflare";

const key = Buffer.alloc(32, 0xab);
const coverageKey = Buffer.alloc(32, 8);
const origin = "https://api.nntune.com";
const canary = "canary-query-forest canary-name canary-nick 889902336000000077";
const fixtures = JSON.parse(await readFile(new URL("./fixtures/music/catalogue.json", import.meta.url), "utf8"));

function signed(target: string, method = "GET", time = Math.floor(Date.now() / 1000), body = "", secret = key, direction = 1) {
  const nonce = randomBytes(16);
  const number = (value: number) => {
    const bytes = Buffer.alloc(8);
    bytes.writeBigUInt64BE(BigInt(value));
    return bytes;
  };
  const mac = createHmac("sha256", secret).update("two-music-control-v1").update(Buffer.from([direction]));
  for (const field of [method, target]) mac.update(number(Buffer.byteLength(field))).update(field);
  mac.update(createHash("sha256").update(body).digest()).update(number(time)).update(nonce);
  return { method, body: body || undefined, headers: {
    "x-music-timestamp": String(time), "x-music-nonce": nonce.toString("hex"),
    "x-music-signature": mac.digest("hex"),
  } };
}

test("signed local search publishes complete cursor snapshots and sends only page cursors to NNTune", { timeout: 45_000 }, async (t) => {
  const entry = new URL("../src/music/index.ts", import.meta.url).pathname;
  const bundle = await build({
    stdin: { resolveDir: new URL(".", import.meta.url).pathname, contents: `
      import worker, { Catalogue, MusicControl } from ${JSON.stringify(entry)};
      // Public requests use the real default export; the rest model the
      // private MUSIC_CONTROL service-binding entrypoint.
      export default {
        fetch(request, env, ctx) {
          if (new URL(request.url).hostname === "public") return worker.fetch(request, env, ctx);
          return fetch("https://gate.fixture/arrived").then(() => new MusicControl(ctx, env).fetch(request));
        },
      };
      const realNow = Date.now;
      // Inside workerd, so the page reader sees a real stream error, not a body the bridge ends cleanly.
      let cut = null;
      const realFetch = globalThis.fetch;
      globalThis.fetch = (input, init) => {
        const mode = new URL(input instanceof Request ? input.url : input).hostname === "api.nntune.com" ? cut : null;
        cut = null;
        if (mode === "reject") return Promise.reject(new TypeError("Network connection lost."));
        if (mode === "body") {
          return realFetch(input, init).then((response) => new Response(new ReadableStream({
            async start(controller) {
              controller.enqueue((await response.arrayBuffer()).slice(0, 8));
              controller.error(new Error("Network connection lost."));
            },
          }), { status: 200 }));
        }
        return realFetch(input, init);
      };
      export class FixtureCatalogue extends Catalogue {
        delay = null;
        ranks = 0;
        probes = 0;
        constructor(ctx, env) {
          super(ctx, env);
          // Count ranking queries without giving Catalogue an RPC-visible hook.
          const sql = this.sql;
          this.sql = { exec: (query, ...bindings) => {
            if (/ MATCH \?/.test(query)) this.ranks++;
            return sql.exec(query, ...bindings);
          } };
          this.wrapSchedule();
        }
        holdSchedule = false;
        wrapSchedule() {
          const schedule = this.schedule;
          this.schedule = async (delay) => {
            if (this.holdSchedule) { // the bootstrap's storage wait, stretched by the test
              this.holdSchedule = false;
              await fetch("https://gate.fixture/hold");
            }
            this.delay = delay;
            return schedule(delay === 0 ? 60_000 : delay);
          };
        }
        async alarm() {}
        async fetch(request) {
          switch (new URL(request.url).pathname) {
            case "/fixture-schedule": return Response.json(this.delay);
            case "/fixture-ranks": return Response.json(this.ranks);
            case "/fixture-similar": return Response.json(this.similar(new URL(request.url).searchParams.get("seed")));
            case "/fixture-legacy-page": return Response.json(this.sql.exec("UPDATE state SET cursor = cursor").toArray());
            case "/fixture-legacy-publish": return Response.json(this.sql.exec("UPDATE state SET published = 1 - published, cursor = NULL").toArray());
            case "/fixture-probes": return Response.json(this.probes);
            case "/fixture-cut-reject": case "/fixture-cut-body": // the next NNTune call fails in transit
              cut = new URL(request.url).pathname.slice("/fixture-cut-".length);
              return Response.json(null);
            case "/fixture-state": return Response.json(this.sql.exec("SELECT cursor, synced, alerted FROM state").one());
            case "/fixture-age": // the last publication is a day and an hour old, and no alert has fired
              return Response.json(this.sql.exec("UPDATE state SET synced = synced - 90000000, alerted = 0").toArray());
            case "/fixture-age-scan": // the scan in progress began a day and an hour ago
              return Response.json(this.sql.exec("UPDATE state SET started = started - 90000000").toArray());
            case "/fixture-corrupt-cursor": // a stored cursor no NNTune page could have produced
              this.sql.exec("UPDATE state SET cursor = 'bad cursor'");
              this.sql.exec("UPDATE artist_state SET cursor = 'bad cursor'");
              this.sql.exec("UPDATE similar_state SET cursor = 'bad cursor'");
              return Response.json(this.sql.exec("INSERT OR IGNORE INTO cursors VALUES ('bad cursor')").toArray());
            case "/release/catalogue":
              this.probes++;
              return super.fetch(request);
            case "/fixture-freeze": { // stops this isolate's clock at the current millisecond
              const frozen = Date.now();
              Date.now = () => frozen;
              return Response.json(frozen);
            }
            case "/fixture-thaw":
              Date.now = realNow;
              return Response.json(null);
            case "/fixture-block": // holds the input gate until the test releases it
              await this.ctx.blockConcurrencyWhile(() => fetch("https://gate.fixture/hold"));
              return Response.json(null);
            case "/fixture-unschedule": // the next search bootstraps the alarm, held by the test
              await this.ctx.storage.deleteAlarm();
              this.holdSchedule = true;
              return Response.json(null);
            case "/fixture-step":
              await super.alarm();
              return Response.json(this.delay);
            case "/fixture-change-index": {
              const { published } = this.sql.exec("SELECT published FROM state").one();
              this.sql.exec("UPDATE tracks" + published + " SET mbid = '10000000-0000-4000-8000-000000000003'");
              return Response.json(null);
            }
            default: return super.fetch(request);
          }
        }
      }`,
    },
    bundle: true, write: false, format: "esm", platform: "neutral", external: ["cloudflare:workers"],
  });
  const calls: string[] = [];
  let redirect = false;
  let failWith: number | undefined; // one upstream refusal with this status
  let holdPage: (() => Promise<void>) | undefined;
  const newGate = () => ({ entered: Promise.withResolvers<void>(), release: Promise.withResolvers<void>() });
  let gate = newGate();
  const arrivals: number[] = []; // when each control call reached the Worker, before its Durable Object
  let gateEnteredAt = 0; // when the Durable Object last reached a held gate
  const [seed] = fixtures.first.items;
  const related = { ...seed, mbid: "10000000-0000-4000-8000-000000000003", title: "Another Song", artist: "Alias", artist_credit: [],
    // Malformed optional fields are dropped without failing the page.
    release_group_mbid: "not-an-mbid", genres: "jazz", tags: [1, null, ""] };
  const firstPublication = [fixtures.first, { ...fixtures.last, items: [...fixtures.last.items, related] }];
  let pages = [fixtures.first];
  const pair = { NNTUNE_ACCESS_CLIENT_ID: "access-id.fixture", NNTUNE_ACCESS_CLIENT_SECRET: "access-secret-fixture" };
  let access: Record<string, string> = pair;
  let releaseBindings: Record<string, string | { id: string }> = {
    MUSIC_CATALOGUE_HMAC: coverageKey.toString("hex"), CF_VERSION_METADATA: { id: "fixture-version" },
  };
  const options = (suffix = "") => convertV4MiniflareOptions({
    modules: true, script: bundle.outputFiles[0]!.text + suffix, compatibilityDate: "2026-09-29",
    durableObjects: { CATALOGUE: { className: "FixtureCatalogue", useSQLite: true } },
    bindings: {
      MUSIC_CONTROL_HMAC: key.toString("hex"),
      ...releaseBindings,
      NNTUNE_API_BASE: origin, NNTUNE_API_KEY: "ntk_fixture_only", ...access,
    },
    outboundService: async (request: Request) => {
      if (new URL(request.url).hostname === "gate.fixture") {
        if (new URL(request.url).pathname === "/arrived") return (arrivals.push(Date.now()), new Response(null));
        gateEnteredAt = Date.now();
        gate.entered.resolve();
        await gate.release.promise;
        return new Response(null);
      }
      // Live search is down here, so every search below is answered by the local index.
      if (new URL(request.url).pathname === "/v1/search") return new Response(null, { status: 503 });
      calls.push(request.url); // recorded before any assertion, so a refused call still counts
      assert.equal(request.method, "GET");
      assert.equal(new URL(request.url).searchParams.get("limit"), "100");
      // Bearer key plus, when set, NNTune's Cloudflare Access service token pair.
      const sent = [...request.headers].filter(([name]) => name === "authorization" || name.startsWith("cf-access-"));
      const expected = [["authorization", "Bearer ntk_fixture_only"],
        ...Object.entries(access).map(([name, value]) => [name === "NNTUNE_ACCESS_CLIENT_ID" ? "cf-access-client-id" : "cf-access-client-secret", value])];
      assert.deepEqual(sent.sort(), expected.sort());
      assert.equal(await request.text(), "");
      if (redirect) return Response.redirect("https://musicbrainz.org/", 302);
      if (failWith !== undefined) {
        const status = failWith;
        failWith = undefined;
        return new Response(null, { status });
      }
      await holdPage?.();
      const page = pages.shift();
      return page ? Response.json(page) : new Response(null, { status: 503 });
    },
  });
  const mf = new Miniflare(options());
  t.after(() => mf.dispose());
  const fixture = async (path: string) => {
    const ns = await mf.getDurableObjectNamespace("CATALOGUE");
    const result = await ns.getByName("nntune").fetch(`https://worker/fixture-${path}`);
    return result.json();
  };
  const step = () => fixture("step");
  const similar = (seed: string) => fixture(`similar?seed=${seed}`);
  const route = "/internal/search";
  const ask = (body: string) => signed(route, "POST", undefined, body);
  const live = (q: string) => JSON.stringify({ q, expires_at_ms: Date.now() + 5_000 });
  const search = (q: string) => mf.dispatchFetch(`https://worker${route}`, ask(live(q)));
  const firstPage = `${origin}/v1/tracks?limit=100`;
  const nextPage = `${firstPage}&cursor=${fixtures.first.next_cursor}`;
  const assertWarming = async (response: Response) => {
    assert.equal(response.status, 503);
    assert.equal(response.headers.get("cache-control"), "no-store");
    assert.equal(await response.text(), "");
  };
  assert.equal((await mf.dispatchFetch(`https://public${route}`, ask('{"q":"rain"}'))).status, 404);
  // Search text never rides in a URL: GET and query strings are not routes.
  const query = `${route}?q=rain`;
  assert.equal((await mf.dispatchFetch(`https://worker${query}`, signed(query))).status, 404);
  assert.equal((await mf.dispatchFetch(`https://worker${route}?`, signed(`${route}?`, "POST", undefined, '{"q":"rain"}'))).status, 404);
  assert.equal((await mf.dispatchFetch(`https://worker${query}`, signed(query, "POST", undefined, '{"q":"rain"}'))).status, 404);
  assert.equal((await mf.dispatchFetch(`https://worker${route}`, { method: "POST", body: '{"q":"rain"}' })).status, 401);
  assert.equal((await mf.dispatchFetch(`https://worker${route}`, signed(route, "POST", 0, '{"q":"rain"}'))).status, 401);
  await assertWarming(await search("rain"));
  const replay = ask(live("rain"));
  const race = await Promise.all([0, 1].map(() => mf.dispatchFetch(`https://worker${route}`, replay)));
  assert.deepEqual(race.map((response) => response.status).sort(), [401, 503]);
  assert.deepEqual(calls, []);
  assert.equal((await mf.dispatchFetch(`https://worker${route}`, { ...ask(live("rain")), body: live("changed") })).status, 401);
  // Every search names its expiry: a bare query is refused before ranking.
  for (const body of ["", "rain", '{"q":"rain"}', '{"q":1}', '{"q":"rain","x":1}', '["rain"]', "null"]) {
    assert.equal((await mf.dispatchFetch(`https://worker${route}`, ask(body))).status, 400, body);
  }
  assert.equal(await fixture("schedule"), 0); // First authorized search bootstraps the alarm.
  const sync = "/internal/catalogue/sync";
  assert.equal((await mf.dispatchFetch(`https://worker${sync}`, { ...signed(sync, "POST"), body: "payload" })).status, 401);
  assert.equal((await mf.dispatchFetch(`https://worker${sync}`, signed(sync, "POST", undefined, "payload"))).status, 400);
  assert.equal((await mf.dispatchFetch(`https://worker${sync}`, signed(sync, "POST"))).status, 202);
  assert.equal(await step(), 1);
  assert.equal(await similar(seed.mbid), null);
  await assertWarming(await search("rain"));
  assert.equal(await step(), 60_000); // The first refresh fails on its second page and keeps its cursor.
  await assertWarming(await search("rain"));
  assert.equal(await fixture("schedule"), 60_000);
  assert.equal(await fixture("ranks"), 0);
  pages = firstPublication.slice(1);
  await mf.setOptions(options("\n// reload with cursor persisted"));
  await assertWarming(await search("rain"));
  assert.equal(await step(), 6 * 60 * 60 * 1000);
  const [group, last] = [seed.release_group_mbid, fixtures.last.items[0]];
  const none = { artist_mbid: null, recordings: [], release_group_mbid: null, release_group_recordings: [], genres: [], tags: [], label_recordings: [] };
  for (let n = 0; n < 5; n++) { // the random label window never changes a small label's recordings
    assert.deepEqual(await similar(seed.mbid), { artist_mbid: seed.artist_mbid, recordings: [seed.mbid, related.mbid],
      release_group_mbid: group, release_group_recordings: [seed.mbid, last.mbid], genres: ["cafe", "jazz"], tags: ["live"],
      label_recordings: [seed.mbid, last.mbid] });
  }
  // Without an artist, the release group and tags still serve; without any optional field, only the artist does.
  assert.deepEqual(await similar(last.mbid), { ...none, release_group_mbid: group, release_group_recordings: [seed.mbid, last.mbid],
    tags: ["live"], label_recordings: [seed.mbid, last.mbid] });
  assert.deepEqual(await similar(related.mbid), { ...none, artist_mbid: seed.artist_mbid, recordings: [seed.mbid, related.mbid] });
  assert.equal(await similar("invalid"), null);
  const match = await search("cafe koji");
  assert.equal(match.status, 200);
  assert.deepEqual((await match.json()).map((row) => row.title), ["Café Rain"]);
  const noMatch = await search("unmatched recording");
  assert.equal(noMatch.status, 200);
  assert.deepEqual(await noMatch.json(), []);
  assert.deepEqual(await (await search('" AND *')).json(), []);
  assert.equal((await search("a".repeat(161))).status, 400);
  // A full-length multibyte query fits the signed body; the limit counts UTF-16 units.
  assert.deepEqual(await (await search("語".repeat(160))).json(), []);
  assert.deepEqual(await (await search("𝄞".repeat(80))).json(), []);
  assert.equal((await search("語".repeat(161))).status, 400);
  assert.deepEqual(await (await search(canary)).json(), []);
  // A search its caller stopped waiting for is refused before ranking; the
  // expiry rides in the signed body and may not outlast the relay window.
  const expiring = (expires: unknown) => mf.dispatchFetch(`https://worker${route}`, ask(JSON.stringify({ q: "night rain", expires_at_ms: expires })));
  assert.equal((await expiring(Date.now() - 1)).status, 408);
  for (const expires of [Date.now() + 60_000, String(Date.now() + 5_000), 1.5, 0, null]) {
    assert.equal((await expiring(expires)).status, 400, String(expires));
  }
  assert.equal((await mf.dispatchFetch(`https://worker${route}`, ask(JSON.stringify({ q: "rain", expires_at_ms: Date.now() + 5_000, x: 1 })))).status, 400);
  assert.equal((await expiring(Date.now() + 5_000)).status, 200);
  // The expiry is the first refused millisecond: on a frozen clock, a search
  // expiring now is refused unranked and one expiring a millisecond later ranks.
  const beforeEdge = await fixture("ranks");
  const frozen = await fixture("freeze");
  assert.equal((await expiring(frozen)).status, 408);
  assert.equal(await fixture("ranks"), beforeEdge);
  assert.equal((await expiring(frozen + 1)).status, 200);
  assert.equal(await fixture("ranks"), beforeEdge + 1);
  await fixture("thaw");
  // Searches queued behind a held input gate: the one that lapses while it
  // waits is refused without ranking; the one still live is ranked. The gate
  // opens only after both reached the Worker live and the short one lapsed.
  const until = async (time: number) => { while (Date.now() <= time) await new Promise((resolve) => setTimeout(resolve, 10)); };
  const ranked = await fixture("ranks");
  const held = fixture("block");
  await gate.entered.promise;
  const mark = arrivals.length;
  const lapsing = Date.now() + 500;
  const queued = [expiring(lapsing), expiring(Date.now() + 5_000)];
  while (arrivals.length < mark + 2) await new Promise((resolve) => setTimeout(resolve, 5));
  assert.ok(arrivals.slice(mark).every((time) => time < lapsing), "both searches arrived live");
  await until(lapsing);
  gate.release.resolve();
  await held;
  assert.deepEqual(await Promise.all(queued.map(async (response) => (await response).status)), [408, 200]);
  assert.equal(await fixture("ranks"), ranked + 1);
  // A search that reaches its own alarm bootstrap live and lapses there is not ranked.
  gate = newGate();
  await fixture("unschedule");
  const bootstrapExpiry = Date.now() + 500;
  const bootstrapping = expiring(bootstrapExpiry);
  await gate.entered.promise;
  assert.ok(gateEnteredAt < bootstrapExpiry, "the search reached the bootstrap live");
  await until(bootstrapExpiry);
  gate.release.resolve();
  assert.equal((await bootstrapping).status, 408);
  assert.equal(await fixture("ranks"), ranked + 1);
  const initial = await (await search("night rain")).json();
  assert.equal(initial.length, 2);
  assert.deepEqual(calls, [firstPage, nextPage, nextPage]);
  const coverageRoute = "/release/catalogue";
  const coverageUrl = `https://public${coverageRoute}`;
  const after = String(Date.now());
  const proof = (body = after, target = coverageUrl, secret = coverageKey) => signed(target, "POST", undefined, body, secret, 3);
  const coverage = () => mf.dispatchFetch(coverageUrl, proof());
  assert.equal((await mf.dispatchFetch(`https://worker${coverageRoute}`, proof())).status, 404);
  assert.equal((await mf.dispatchFetch(coverageUrl, { method: "POST" })).status, 401);
  assert.equal((await mf.dispatchFetch(coverageUrl, proof(after, coverageUrl, key))).status, 401);
  assert.equal((await mf.dispatchFetch(coverageUrl, proof(after, `https://different${coverageRoute}`))).status, 401);
  assert.equal((await mf.dispatchFetch(coverageUrl, proof("1".repeat(17)))).status, 401);
  assert.equal(await fixture("probes"), 0);
  assert.equal((await mf.dispatchFetch(coverageUrl, proof(String(Date.now() - 600_001)))).status, 400);
  const once = proof();
  assert.equal((await mf.dispatchFetch(`https://public${coverageRoute}`, once)).status, 202);
  assert.equal((await mf.dispatchFetch(`https://public${coverageRoute}`, once)).status, 401);
  pages = [fixtures.first, fixtures.first];
  await step();
  assert.deepEqual(await (await search("night rain")).json(), initial);
  assert.equal((await coverage()).status, 202);
  await fixture("legacy-page");
  assert.equal(await step(), 1);
  assert.equal(calls.at(-1), firstPage);
  assert.deepEqual((await similar(seed.mbid)).recordings, [seed.mbid, related.mbid]);
  pages = [fixtures.first];
  assert.equal(await step(), 60_000); // Repeated cursor rolls back the incomplete refresh.
  assert.equal((await coverage()).status, 202);
  assert.deepEqual(await (await search("night rain")).json(), initial);
  assert.equal(await step(), 60_000); // 503 preserves the published snapshot.
  assert.deepEqual(await (await search("night rain")).json(), initial);
  redirect = true;
  const before = calls.length;
  await step();
  assert.deepEqual(calls.slice(before), [firstPage]);
  assert.deepEqual(await (await search("night rain")).json(), initial);
  redirect = false;
  await fixture("legacy-publish");
  assert.equal(await similar(seed.mbid), null);
  pages = [fixtures.last];
  const entered = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  holdPage = () => {
    entered.resolve();
    return resume.promise;
  };
  const refresh = step();
  await entered.promise;
  try {
    assert.equal((await mf.dispatchFetch(`https://worker${sync}`, signed(sync, "POST"))).status, 202);
    assert.equal(await fixture("schedule"), 60_000);
  } finally {
    resume.resolve();
  }
  assert.equal(await refresh, 6 * 60 * 60 * 1000);
  assert.deepEqual((await (await search("rain")).json()).map((row) => row.title), ["Rain Again"]);
  assert.equal(await similar(seed.mbid), null);
  const receiptProbe = proof();
  const complete = await mf.dispatchFetch(coverageUrl, receiptProbe);
  const account = { count: 1, sha256: createHash("sha256").update(fixtures.last.items[0].mbid + "\n").digest("hex") };
  assert.equal(complete.headers.get("x-music-version-id"), "fixture-version");
  assert.equal(complete.headers.get("cache-control"), "no-store");
  const receipt = await complete.text();
  const signedReceipt = `two-music-catalogue-receipt-v1\n${receiptProbe.headers["x-music-nonce"]}\nfixture-version\n${receipt}`;
  assert.equal(complete.headers.get("x-music-receipt-mac"), createHmac("sha256", coverageKey).update(signedReceipt).digest("hex"));
  assert.deepEqual(JSON.parse(receipt), { account, search: account });
  await fixture("change-index");
  const divergent = await (await coverage()).json() as { account: unknown; search: { count: number } };
  assert.deepEqual(divergent.account, account);
  assert.equal(divergent.search.count, account.count);
  assert.notDeepEqual(divergent.search, account);
  for (const [secret, status, arrivals] of [[coverageKey, 503, 1], [key, 401, 0], [null, 404, 0]] as const) {
    releaseBindings = secret ? { MUSIC_CATALOGUE_HMAC: secret.toString("hex").toUpperCase() } : {};
    await mf.setOptions(options(`\n// reload for coverage status ${status}`));
    assert.equal((await mf.dispatchFetch(coverageUrl, proof(after, coverageUrl, secret ?? coverageKey))).status, status);
    assert.equal(await fixture("probes"), arrivals);
  }
  // A late-page outage keeps the staged pages and resumes at the committed
  // cursor, across a Durable Object reload, while search serves the last publication.
  const tracksUrl = `${origin}/v1/tracks?limit=100`;
  const track = (n: number, title: string) => ({ ...fixtures.last.items[0], mbid: `10000000-0000-4000-8000-00000000010${n}`, title });
  const scan = [
    { items: [track(1, "Storm One")], next_cursor: "c-one" },
    { items: [track(2, "Storm Two")], next_cursor: "c-two" },
    { items: [track(3, "Storm Three")], next_cursor: null },
  ];
  const titles = async (q: string) => (await (await search(q)).json() as { title: string }[]).map((row) => row.title).sort();
  const state = () => fixture("state") as Promise<{ cursor: string | null; synced: number; alerted: number }>;
  const lastPublication = await titles("rain");
  assert.deepEqual(lastPublication, ["Rain Again"]);
  const { synced: publishedAt } = await state();
  pages = scan.slice(0, 2);
  assert.equal(await step(), 1);
  assert.equal(await step(), 1);
  const late = calls.length;
  assert.equal(await step(), 60_000); // 503 on the third page
  assert.equal((await state()).cursor, "c-two");
  await mf.setOptions(options("\n// reload mid-refresh after an upstream outage"));
  failWith = 429;
  assert.equal(await step(), 60_000);
  const { cursor: kept, synced: unchanged } = await state();
  assert.deepEqual([kept, unchanged], ["c-two", publishedAt]);
  for (const mode of ["reject", "body"]) {
    await fixture(`cut-${mode}`);
    assert.equal(await step(), 60_000, mode);
    assert.equal((await state()).cursor, "c-two", mode);
  }
  assert.deepEqual(await titles("storm"), []); // staged pages stay unpublished
  assert.deepEqual(await titles("rain"), lastPublication);
  pages = scan.slice(2);
  assert.equal(await step(), 6 * 60 * 60 * 1000);
  assert.deepEqual(calls.slice(late), Array(4).fill(`${tracksUrl}&cursor=c-two`));
  // The final page publishes every staged page at once.
  assert.deepEqual(await titles("storm"), ["Storm One", "Storm Three", "Storm Two"]);
  assert.deepEqual(await titles("rain"), []);
  assert.equal((await state()).cursor, null);
  // NNTune refusing a cursor, a page repeating its cursor, or a malformed
  // stored cursor restarts the scan from the first page.
  pages = [scan[0]];
  assert.equal(await step(), 1);
  failWith = 400;
  const refused = calls.length;
  assert.equal(await step(), 60_000);
  assert.equal((await state()).cursor, null);
  pages = [scan[0], scan[0]];
  assert.equal(await step(), 1);
  assert.equal(await step(), 60_000); // c-one again
  assert.equal((await state()).cursor, null);
  await fixture("corrupt-cursor");
  pages = [scan[0]];
  assert.equal(await step(), 1);
  assert.deepEqual(calls.slice(refused), [`${tracksUrl}&cursor=c-one`, tracksUrl, `${tracksUrl}&cursor=c-one`, tracksUrl]);
  assert.deepEqual(await titles("storm"), ["Storm One", "Storm Three", "Storm Two"]);
  // A refresh stuck on an outage still raises the 24-hour stale alert once per six hours.
  await fixture("age");
  assert.equal(await step(), 60_000);
  const stale = await state();
  assert.equal(stale.cursor, "c-one");
  assert.ok(stale.alerted > 0, "the stale alert fired");
  assert.equal(await step(), 60_000);
  assert.equal((await state()).alerted, stale.alerted);
  // A scan still failing a day after it began starts over from the first page.
  await fixture("age-scan");
  assert.equal(await step(), 60_000);
  assert.equal((await state()).cursor, null);
  const restarted = calls.length;
  pages = [...scan];
  assert.equal(await step(), 1);
  assert.equal(await step(), 1);
  assert.equal(await step(), 6 * 60 * 60 * 1000);
  assert.deepEqual(calls.slice(restarted), [tracksUrl, `${tracksUrl}&cursor=c-one`, `${tracksUrl}&cursor=c-two`]);
  assert.equal((await state()).cursor, null);
  // A half-set Access pair is a configuration error: no NNTune call is made.
  access = { NNTUNE_ACCESS_CLIENT_ID: pair.NNTUNE_ACCESS_CLIENT_ID };
  await mf.setOptions(options("\n// reload with half an Access pair"));
  const halfSet = calls.length;
  assert.equal(await step(), 60_000);
  assert.deepEqual(calls.slice(halfSet), []);
  // A whitespace-only Access secret is just as broken: no NNTune call.
  access = { ...pair, NNTUNE_ACCESS_CLIENT_SECRET: "   " };
  await mf.setOptions(options("\n// reload with a blank Access secret"));
  assert.equal(await step(), 60_000);
  assert.deepEqual(calls.slice(halfSet), []);
  // With no Access pair, only the bearer key is sent.
  access = {};
  pages = [fixtures.last];
  await mf.setOptions(options("\n// reload without an Access pair"));
  assert.equal(await step(), 6 * 60 * 60 * 1000);
  assert.deepEqual(calls.slice(halfSet), [firstPage]);
  pages = [{ items: [], next_cursor: null }];
  assert.equal(await step(), 6 * 60 * 60 * 1000);
  const empty = await search("rain");
  assert.equal(empty.status, 200);
  assert.deepEqual(await empty.json(), []);
});
