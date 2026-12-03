import { strict as assert } from "node:assert";
import { timingSafeEqual } from "node:crypto";
import { test } from "node:test";
import { smoke, type SmokeEnv } from "../src/music/staging.ts";

const GUILD = "100000000000000001";
const CHANNEL = "200000000000000001";
const KEY = "a".repeat(64); // a fixture smoke key, not a credential

function env(grant: object, epochHeader = "4", stopped = true, launched = true) {
  const calls: string[] = [];
  const value = {
    MUSIC_SMOKE_AUTH: KEY, MUSIC_SMOKE_EXPIRES_AT: String(Date.now() + 60_000),
    MUSIC_GUILD_ID: GUILD, MUSIC_SMOKE_CHANNEL_ID: CHANNEL,
    GUILD_MUSIC: { getByName: (name: string) => ({
      lease: async (guild: string, channel: string) => (calls.push(`lease ${name} ${guild} ${channel}`), grant),
      release: async (identity: number, epoch: number) => { calls.push(`release ${identity} ${epoch}`); },
    }) },
    MUSIC_BOT: { getByName: (name: string) => ({
      launch: async (session: object) => {
        calls.push(`launch ${name} ${JSON.stringify(session)}`);
        if (!launched) throw Error("previous container still running");
      },
      fetch: async (url: string) => (calls.push(`fetch ${url}`),
        Response.json({ opus_frames_sent: 55, media_datagrams: 0 }, { headers: { "x-music-epoch": epochHeader } })),
      stopAndConfirm: async (epoch: number) => (calls.push(`stop ${epoch}`), stopped),
    }) },
  } as unknown as SmokeEnv;
  return { value, calls };
}

const post = (key = KEY, path = "/smoke", method = "POST") =>
  new Request(`https://test.invalid${path}`, { method, headers: { authorization: `Bearer ${key}` } });

test("the smoke runs one join through lease, launch, receipt and confirmed stop", async () => {
  Object.defineProperty(crypto.subtle, "timingSafeEqual", { configurable: true, value: timingSafeEqual });
  try {
    const live = env({ identity: 2, epoch: 4 });
    const response = await smoke(post(), live.value);
    assert.equal(response.status, 200);
    assert.deepEqual(await response.json(), { opus_frames_sent: 55, media_datagrams: 0 });
    assert.deepEqual(live.calls, [
      `lease ${GUILD} ${GUILD} ${CHANNEL}`,
      `launch ${GUILD}:2 {"guild":"${GUILD}","channel":"${CHANNEL}","identity":2,"epoch":4}`,
      "fetch http://container/receipt", "stop 4", "release 2 4",
    ]);
    // A receipt from another launch is refused; an unconfirmed stop keeps the lease.
    const stale = env({ identity: 1, epoch: 4 }, "3", false);
    assert.equal((await smoke(post(), stale.value)).status, 409);
    assert.deepEqual(stale.calls.slice(-1), ["stop 4"]);
    // A good receipt whose container did not confirm its exit is not a delivered join.
    const lingering = env({ identity: 1, epoch: 4 }, "4", false);
    const kept = await smoke(post(), lingering.value);
    assert.equal(kept.status, 502);
    assert.deepEqual(await kept.json(), { opus_frames_sent: 55, media_datagrams: 0 });
    // A launch refused because another request holds the epoch never stops that container.
    const refused = env({ identity: 1, epoch: 4 }, "4", true, false);
    await assert.rejects(smoke(post(), refused.value));
    assert.deepEqual(refused.calls.map((call) => call.split(" ")[0]), ["lease", "launch"]);
    const busy = env({ busy: [CHANNEL] });
    assert.equal((await smoke(post(), busy.value)).status, 409);
    assert.equal(busy.calls.length, 1);
  } finally {
    Reflect.deleteProperty(crypto.subtle, "timingSafeEqual");
  }
});

test("without its key, or with a wrong one, the origin starts nothing", async () => {
  Object.defineProperty(crypto.subtle, "timingSafeEqual", { configurable: true, value: timingSafeEqual });
  try {
    const live = env({ identity: 1, epoch: 1 });
    assert.equal((await smoke(post(KEY, "/smoke", "GET"), live.value)).status, 404);
    assert.equal((await smoke(post(KEY, "/other"), live.value)).status, 404);
    assert.equal((await smoke(post("b".repeat(64)), live.value)).status, 401);
    const production = { ...live.value, MUSIC_SMOKE_AUTH: undefined };
    assert.equal((await smoke(post(), production)).status, 404);
    for (const expiry of [undefined, "0", String(Date.now() - 1), "soon"]) {
      assert.equal((await smoke(post(), { ...live.value, MUSIC_SMOKE_EXPIRES_AT: expiry })).status, 404);
    }
    assert.equal((await smoke(post(), { ...live.value, MUSIC_SMOKE_CHANNEL_ID: "0" })).status, 503);
    assert.deepEqual(live.calls, []);
  } finally {
    Reflect.deleteProperty(crypto.subtle, "timingSafeEqual");
  }
});
