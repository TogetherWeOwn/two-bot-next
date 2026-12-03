import assert from "node:assert/strict";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { test } from "node:test";
import { controlRequest, forwardControl, relayControl } from "../src/music-bridge.ts";
import { MAX_CONTROL_BODY, verifiedNonce } from "../src/music/control.ts";
import { fitted } from "../src/music/index.ts";

const key = Buffer.alloc(32, 9);
const now = 1_800_000_000;

function signed(target: string, body: string, method = "POST") {
  const nonce = randomBytes(16);
  const number = (value: number) => {
    const bytes = Buffer.alloc(8);
    bytes.writeBigUInt64BE(BigInt(value));
    return bytes;
  };
  const mac = createHmac("sha256", key).update("two-music-control-v1\x01");
  for (const field of [method, target]) mac.update(number(Buffer.byteLength(field))).update(field);
  mac.update(createHash("sha256").update(body).digest()).update(number(now)).update(nonce);
  return {
    "x-music-timestamp": String(now), "x-music-nonce": nonce.toString("hex"), "x-music-signature": mac.digest("hex"),
  };
}

function recorder(response = () => Response.json({ ok: true }, { headers: { "set-cookie": "a=b", "x-leak": "1" } })) {
  const seen: Request[] = [];
  return { seen, fetch: async (request: Request) => { seen.push(request); return response(); } } as unknown as Fetcher & { seen: Request[] };
}

test("the envelope covers the exact body", async () => {
  const target = "/internal/session/play";
  const huge = "x".repeat(MAX_CONTROL_BODY + 1);
  const verify = (body: string, headers = signed(target, '{"g":1}'), at = now) =>
    verifiedNonce(new Request(`https://m${target}`, { method: "POST", headers, body: body || null }), key.toString("hex"), at);
  assert.equal(new TextDecoder().decode((await verify('{"g":1}'))?.body), '{"g":1}');
  for (const body of ['{"g":2}', ""]) assert.equal(await verify(body), undefined);
  assert.equal(await verify(huge, signed(target, huge)), undefined);
  assert.equal(await verify('{"g":1}', undefined, now + 61), undefined);
});

test("forwarding keeps only the signed headers, target and bounded body", async () => {
  assert.equal((await forwardControl(new Request("http://music.internal/internal/search"), undefined, "https://x")).status, 503);
  const target = recorder();
  for (const target of ["/internal/search?q=member%20text", "/internal/search?"]) {
    assert.equal((await forwardControl(new Request(`http://music.internal${target}`), recorder(), "https://m")).status, 400);
  }
  const response = await forwardControl(new Request("http://music.internal/internal/search", {
    headers: { ...signed("/internal/search", "", "GET"), authorization: "Bearer no", "x-two-bot-deployment-id": "spoof", cookie: "c" },
  }), target, "https://two-music.internal");
  assert.equal(response.status, 200);
  assert.deepEqual(await response.json(), { ok: true });
  assert.deepEqual([...response.headers.keys()].sort(), ["cache-control", "content-type"]);
  const [forwarded] = target.seen;
  assert.equal(forwarded!.url, "https://two-music.internal/internal/search");
  assert.deepEqual([...forwarded!.headers.keys()].sort(), ["x-music-nonce", "x-music-signature", "x-music-timestamp"]);
  assert.equal(forwarded!.redirect, "manual");

  const body = '{"guild_id":"1"}';
  await forwardControl(new Request("http://music.internal/internal/x", { method: "POST", body, headers: { "content-type": "application/json" } }), target, "https://m");
  assert.equal(await target.seen[1]!.text(), body);
  assert.equal(target.seen[1]!.headers.get("content-type"), "application/json");

  for (const request of [
    new Request("http://music.internal/ops/config"),
    new Request("http://music.internal/internal/x", { method: "PUT" }),
    new Request("http://music.internal/internal/x", { method: "POST", body: "x".repeat(MAX_CONTROL_BODY + 1) }),
  ]) assert.equal((await forwardControl(request, target, "https://m")).status, 400);
  assert.equal(target.seen.length, 2);

  for (const failing of [recorder(() => { throw Error("down"); }), recorder(() => new Response("x".repeat(MAX_CONTROL_BODY + 1)))]) {
    assert.equal((await forwardControl(new Request("http://m/internal/x"), failing, "https://m")).status, 503);
  }
});

// Node unrefs AbortSignal.timeout; a ref'd timer keeps the stalled cases observable.
function deadline(ms: number) {
  const controller = new AbortController();
  setTimeout(() => controller.abort(), ms);
  return controller.signal;
}

test("a stalled body or upstream misses the deadline and error text never crosses", async () => {
  const stalled = new Request("http://m/internal/x", { method: "POST", body: new ReadableStream({ pull: () => new Promise(() => {}) }), duplex: "half" } as RequestInit);
  assert.equal(await controlRequest(stalled, "https://m", deadline(20)), undefined);
  const broken = new Request("http://m/internal/x", { method: "POST", body: new ReadableStream({ pull: (c) => c.error(Error("reset")) }), duplex: "half" } as RequestInit);
  assert.equal(await controlRequest(broken, "https://m", deadline(20)), undefined);
  const forward = new Request("https://m/internal/x");
  const late = await relayControl(() => new Promise(() => {}), forward, deadline(20));
  assert.equal(late.status, 503);
  const failed = await relayControl(async () => new Response("TypeError: secret stack", { status: 500 }), forward, deadline(20));
  assert.deepEqual([failed.status, await failed.text()], [503, ""]);
  const refused = await relayControl(async () => new Response("diagnostic", { status: 429 }), forward, deadline(20));
  assert.deepEqual([refused.status, await refused.text()], [429, ""]);
  let sent = false;
  const expired = await relayControl(async () => { sent = true; return new Response(); }, forward, AbortSignal.abort());
  assert.deepEqual([expired.status, sent], [503, false]);
});

test("search answers keep whole best-ranked rows within the relay cap", () => {
  const row = (n: number) => ({ mbid: String(n), title: "é".repeat(1024), artist: "a".repeat(1024), release: "r".repeat(1024) });
  const rows = Array.from({ length: 25 }, (_, n) => row(n));
  const body = fitted(rows);
  assert.ok(Buffer.byteLength(body) <= MAX_CONTROL_BODY);
  assert.deepEqual(JSON.parse(body), rows.slice(0, JSON.parse(body).length));
  assert.ok(JSON.parse(body).length >= 15);
});
