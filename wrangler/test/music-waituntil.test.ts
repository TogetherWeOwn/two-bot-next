import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { interaction, type InteractionEnv } from "../src/music/interactions.ts";
import { REQUEST_ID_HEADER } from "../src/request-id.ts";

const [GUILD, CHANNEL, USER, APP, MESSAGE, ROLE, PRESS_ID] = [
  "100000000000000001", "200000000000000001", "300000000000000001",
  "400000000000000001", "500000000000000001", "600000000000000001", "700000000000000001",
];
const PAUSE_ID = "twm:k3v9q2m7x4c8b1n5z6w0:41:pause";
const LYRICS_ID = "twm:k3v9q2m7x4c8b1n5z6w0:41:lyrics";
const REQUEST_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const TOKEN = "aW50ZXJhY3Rpb246Zml4dHVyZQ.fixture-secret-token";

const hex = (bytes: ArrayBuffer) => Buffer.from(bytes).toString("hex");

async function signedRequest(keys: CryptoKeyPair, customId: string) {
  const body = JSON.stringify({
    id: PRESS_ID,
    type: 3,
    application_id: APP,
    token: TOKEN,
    guild_id: GUILD,
    channel: { id: CHANNEL },
    message: { id: MESSAGE },
    member: { user: { id: USER }, roles: [ROLE], permissions: "8" },
    data: { component_type: 2, custom_id: customId },
  });
  const timestamp = String(Math.floor(Date.now() / 1000));
  const signature = await crypto.subtle.sign(
    "Ed25519",
    keys.privateKey,
    new TextEncoder().encode(timestamp + body),
  );
  return new Request("https://music.example/interactions/1", {
    method: "POST",
    body,
    headers: {
      "x-signature-ed25519": hex(signature),
      "x-signature-timestamp": timestamp,
      [REQUEST_ID_HEADER]: REQUEST_ID,
    },
  });
}

async function setup(t: TestContext) {
  const keys = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]) as CryptoKeyPair;
  const warns: string[] = [];
  t.mock.method(console, "info", () => {});
  t.mock.method(console, "warn", (line?: unknown) => {
    warns.push(String(line));
  });
  const env = {
    MUSIC_POOL_SIZE: "1",
    MUSIC_GUILD_ID: GUILD,
    MUSIC_BOT_APP_1: APP,
    MUSIC_BOT_PUBKEY_1: hex(await crypto.subtle.exportKey("raw", keys.publicKey)),
    TWO_MUSIC_LYRICS_ENABLED: "1",
    GUILD_MUSIC: {
      getByName: () => ({
        press: async () => "Paused.",
        lyricView: async () => "success",
      }),
    },
    DISCORD_FOLLOWUPS: {
      deliverOutcome: async () => "success",
      editLyricsOutcome: async () => "success",
    },
  } as unknown as InteractionEnv;
  return { keys, env, warns };
}

test("lyrics waitUntil catches post-delivery exceptions without rejecting or leaking tokens", async (t) => {
  const { keys, env, warns } = await setup(t);
  const pending: Promise<unknown>[] = [];
  const response = await interaction(
    await signedRequest(keys, LYRICS_ID),
    env,
    {
      waitUntil: (promise) => pending.push(promise),
      tracing: {
        enterSpan: () => {
          throw new Error(`tracing failure for ${TOKEN}`);
        },
      },
    } as unknown as Parameters<typeof interaction>[2],
    REQUEST_ID,
  );
  assert.equal(response.status, 200);
  await Promise.all(pending);
  assert.equal(pending.length, 1);
  assert.ok(warns.includes(JSON.stringify({
    event: "music_followup_handler_failed",
    request_id: REQUEST_ID,
    delivery: "lyrics_initial",
    error: "Error",
  })));
  assert.ok(warns.every((line) => !line.includes("music_followup_failed") && !line.includes(TOKEN)));
});

test("card reply waitUntil catches post-delivery exceptions without rejecting or leaking tokens", async (t) => {
  const { keys, env, warns } = await setup(t);
  const pending: Promise<unknown>[] = [];
  const response = await interaction(
    await signedRequest(keys, PAUSE_ID),
    env,
    {
      waitUntil: (promise) => pending.push(promise),
      tracing: {
        enterSpan: () => {
          throw new Error(`tracing failure for ${TOKEN}`);
        },
      },
    } as unknown as Parameters<typeof interaction>[2],
    REQUEST_ID,
  );
  assert.equal(response.status, 200);
  await Promise.all(pending);
  assert.equal(pending.length, 1);
  assert.ok(warns.includes(JSON.stringify({
    event: "music_followup_handler_failed",
    request_id: REQUEST_ID,
    delivery: "card_reply",
    error: "Error",
  })));
  assert.ok(warns.every((line) => !line.includes("music_followup_failed") && !line.includes(TOKEN)));
});
