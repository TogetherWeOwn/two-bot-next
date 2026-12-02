import assert from "node:assert/strict";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { test } from "node:test";
import { MusicCallback, musicOutbound, TwoBotContainer } from "../src/index.ts";
import { forwardControl, MUSIC_HOST } from "../src/music-bridge.ts";
import { MAX_CONTROL_BODY, verifiedNonce } from "../src/music/control.ts";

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
  const response = await forwardControl(new Request("http://music.internal/internal/search?q=a%20b", {
    headers: { ...signed("/internal/search?q=a%20b", "", "GET"), authorization: "Bearer no", "x-two-bot-deployment-id": "spoof", cookie: "c" },
  }), target, "https://two-music.internal");
  assert.equal(response.status, 200);
  assert.deepEqual(await response.json(), { ok: true });
  assert.deepEqual([...response.headers.keys()].sort(), ["cache-control", "content-type"]);
  const [forwarded] = target.seen;
  assert.equal(forwarded!.url, "https://two-music.internal/internal/search?q=a%20b");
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

test("the two-bot container reaches music only through the gated outbound host", async () => {
  // Dark module load: no interception is registered, so container startup is unchanged.
  assert.equal(TwoBotContainer.outboundByHost, undefined);
  (globalThis as { __WORKER_ENV__?: object }).__WORKER_ENV__ = { TWO_MUSIC_ENABLED: "1" };
  const enabled = await import(`../src/index.ts?enabled`);
  assert.deepEqual(enabled.TwoBotContainer.outboundByHost, { [MUSIC_HOST]: enabled.musicOutbound });
  const target = recorder();
  const call = (env: object) => musicOutbound(new Request("http://music.internal/internal/search?q=a"), env as never);
  for (const flag of [undefined, "0", "true", " 1"]) {
    assert.equal((await call({ TWO_MUSIC_ENABLED: flag, MUSIC_CONTROL: target })).status, 503);
  }
  assert.equal((await call({ TWO_MUSIC_ENABLED: "1" })).status, 503);
  assert.equal(target.seen.length, 0);
  assert.equal((await call({ TWO_MUSIC_ENABLED: "1", MUSIC_CONTROL: target })).status, 200);
  assert.equal(target.seen[0]!.url, "https://two-music.internal/internal/search?q=a");
});

test("music callbacks enter only the fenced Durable Object route", async () => {
  const seen: Request[] = [];
  const env = (flag?: string) => ({
    TWO_MUSIC_ENABLED: flag, CF_VERSION_METADATA: { id: "version-1" },
    TWO_BOT: { getByName: (name: string) => ({ fetch: async (request: Request) => {
      assert.equal(name, "two-bot");
      seen.push(request);
      return new Response(null, { status: 204 });
    } }) },
  });
  const request = () => new Request("https://two-bot.internal/internal/music/humans-present", {
    method: "POST", headers: { "x-two-bot-deployment-id": "spoof" }, body: "{}",
  });
  assert.equal((await new MusicCallback({} as ExecutionContext, env("0") as never).fetch(request())).status, 404);
  assert.equal((await new MusicCallback({} as ExecutionContext, env("1") as never).fetch(new Request("https://x/ops/config"))).status, 404);
  assert.equal(seen.length, 0);
  assert.equal((await new MusicCallback({} as ExecutionContext, env("1") as never).fetch(request())).status, 204);
  assert.notEqual(seen[0]!.headers.get("x-two-bot-deployment-id"), "spoof");
});
