import { strict as assert } from "node:assert";
import { timingSafeEqual } from "node:crypto";
import { test } from "node:test";
import worker from "../src/music/staging.ts";

test("only an authenticated staging request starts the selected identity", async () => {
  Object.defineProperty(crypto.subtle, "timingSafeEqual", {
    configurable: true,
    value: timingSafeEqual,
  });
  const key = "a".repeat(64);
  const started: string[] = [];
  const env = {
    MUSIC_SMOKE_AUTH: key,
    MUSIC_STAGING_IDENTITY: "s2",
    MUSIC_BOT: { getByName: (name: string) => ({
      smoke: () => { started.push(name); return Response.json({ self_deaf: true, opus_frames_sent: 50 }); },
    }) },
  } as unknown as Parameters<typeof worker.fetch>[1];
  try {
    const request = (path: string, method: string, authorization: string) =>
      worker.fetch(new Request(`https://test.invalid${path}`, { method, headers: { authorization } }), env);
    assert.equal((await request("/smoke", "GET", `Bearer ${key}`)).status, 404);
    assert.equal((await request("/other", "POST", `Bearer ${key}`)).status, 404);
    assert.equal((await request("/smoke", "POST", `Bearer ${"b".repeat(64)}`)).status, 401);
    assert.deepEqual(started, []);
    assert.equal((await request("/smoke", "POST", `Bearer ${key}`)).status, 200);
    assert.deepEqual(started, ["s2"]);
  } finally {
    Reflect.deleteProperty(crypto.subtle, "timingSafeEqual");
  }
});
