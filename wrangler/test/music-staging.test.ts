import { strict as assert } from "node:assert";
import { timingSafeEqual } from "node:crypto";
import { mock, test } from "node:test";
import { RENEW_MS, smoke, type SmokeEnv } from "../src/music/staging.ts";

const GUILD = "100000000000000001";
const CHANNEL = "200000000000000001";
const KEY = "a".repeat(64); // a fixture smoke key, not a credential

function env(grant: object, answered = true, stopped = true, launched = true) {
  const calls: string[] = [];
  const value = {
    MUSIC_SMOKE_AUTH: KEY, MUSIC_SMOKE_EXPIRES_AT: String(Date.now() + 60_000),
    MUSIC_GUILD_ID: GUILD, MUSIC_SMOKE_CHANNEL_ID: CHANNEL,
    GUILD_MUSIC: { getByName: (name: string) => ({
      lease: async (guild: string, channel: string) => (calls.push(`lease ${name} ${guild} ${channel}`), grant),
      release: async (identity: number, epoch: number) => { calls.push(`release ${identity} ${epoch}`); },
      renew: async (identity: number, epoch: number) => (calls.push(`renew ${identity} ${epoch}`), true),
    }) },
    MUSIC_BOT: { getByName: (name: string) => ({
      launch: async (session: object) => {
        calls.push(`launch ${name} ${JSON.stringify(session)}`);
        if (!launched) throw Error("previous container still running");
      },
      receipt: async (epoch: number) => (calls.push(`receipt ${epoch}`), answered
        ? { status: 200, body: '{"opus_frames_sent":55,"media_datagrams":0}' } : null),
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
    assert.deepEqual(await response.json(), { receipt: '{"opus_frames_sent":55,"media_datagrams":0}', stop_confirmed: true });
    assert.deepEqual(live.calls, [
      `lease ${GUILD} ${GUILD} ${CHANNEL}`,
      `launch ${GUILD}:2 {"guild":"${GUILD}","channel":"${CHANNEL}","identity":2,"epoch":4,"qualification":true}`,
      "receipt 4", "stop 4", "release 2 4",
    ]);
    // The receipt is forwarded as raw text, so a duplicate key reaches the strict gate intact.
    const duplicated = env({ identity: 2, epoch: 4 });
    const raw = '{"close_4017":1,"close_4017":0}';
    const twin = duplicated.value.MUSIC_BOT.getByName(`${GUILD}:2`);
    Object.assign(duplicated.value.MUSIC_BOT, { getByName: () => ({ ...twin, receipt: async () => ({ status: 200, body: raw }) }) });
    assert.equal((await (await smoke(post(), duplicated.value)).json()).receipt, raw);
    // No receipt for this epoch is refused; an unconfirmed stop keeps the lease.
    const stale = env({ identity: 1, epoch: 4 }, false, false);
    const refusedReceipt = await smoke(post(), stale.value);
    assert.deepEqual([refusedReceipt.status, await refusedReceipt.json()], [409, { receipt: "", stop_confirmed: false }]);
    assert.deepEqual(stale.calls.slice(-1), ["stop 4"]);
    const lingering = env({ identity: 1, epoch: 4 }, true, false);
    const kept = await smoke(post(), lingering.value);
    assert.equal(kept.status, 502);
    assert.deepEqual(await kept.json(), { receipt: '{"opus_frames_sent":55,"media_datagrams":0}', stop_confirmed: false });
    const refused = env({ identity: 1, epoch: 4 }, true, true, false);
    await assert.rejects(smoke(post(), refused.value));
    assert.deepEqual(refused.calls.map((call) => call.split(" ")[0]), ["lease", "launch"]);
    const busy = env({ busy: [CHANNEL] });
    assert.deepEqual([(await smoke(post(), busy.value)).status, busy.calls.length], [409, 1]);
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
    for (const expiry of [undefined, "0", String(Date.now() - 1), "soon", "Infinity", "1e99", ` ${Date.now() + 60_000}`]) {
      assert.equal((await smoke(post(), { ...live.value, MUSIC_SMOKE_EXPIRES_AT: expiry })).status, 404);
    }
    assert.equal((await smoke(post(), { ...live.value, MUSIC_SMOKE_CHANNEL_ID: "0" })).status, 503);
    const duplicateRooms = Array(4).fill(CHANNEL).join(",");
    assert.equal((await smoke(post(), { ...live.value, MUSIC_POOL_SIZE: "3", MUSIC_SMOKE_CHANNEL_ID: duplicateRooms })).status, 503);
    assert.deepEqual(live.calls, []);
  } finally {
    Reflect.deleteProperty(crypto.subtle, "timingSafeEqual");
  }
});

test("a slow cold start keeps its lease renewed until the stop", async () => {
  Object.defineProperty(crypto.subtle, "timingSafeEqual", { configurable: true, value: timingSafeEqual });
  mock.timers.enable({ apis: ["setInterval"] });
  try {
    const slow = env({ identity: 1, epoch: 9 });
    let started!: () => void;
    const { receipt, stopAndConfirm } = slow.value.MUSIC_BOT.getByName(`${GUILD}:1`);
    const launch = () => new Promise<void>((resolve) => { started = resolve; });
    Object.assign(slow.value.MUSIC_BOT, { getByName: () => ({ launch, receipt, stopAndConfirm }) });
    const pending = smoke(post(), slow.value);
    await Promise.resolve();
    mock.timers.tick(RENEW_MS * 3); // past the 90 s lease while the container starts
    started();
    assert.equal((await pending).status, 200);
    assert.deepEqual(slow.calls.filter((call) => call.startsWith("renew")), ["renew 1 9", "renew 1 9", "renew 1 9"]);
    mock.timers.tick(RENEW_MS * 2); // after the stop, no further renewals
    assert.equal(slow.calls.filter((call) => call.startsWith("renew")).length, 3);
  } finally {
    mock.timers.reset();
    Reflect.deleteProperty(crypto.subtle, "timingSafeEqual");
  }
});

test("three ready players refuse a fourth room until one exit is confirmed", async () => {
  Object.defineProperty(crypto.subtle, "timingSafeEqual", { configurable: true, value: timingSafeEqual });
  try {
    for (const [confirmed, twoReceivers] of [[false, false], [true, false], [true, true]]) {
      const rooms = Array.from({ length: 4 }, (_, i) => `20000000000000000${i + 1}`);
      const live = env({});
      const launched: number[] = [];
      const firstRooms = rooms.slice(0, 3);
      let released = false;
      let overflow = 0;
      let receiptsStarted = 0;
      const lease = async (_guild: string, room: string) => {
        if (room !== rooms[3]) return { identity: rooms.indexOf(room) + 1, epoch: 1 };
        overflow++;
        assert.deepEqual([...launched].slice(0, 3).sort(), [1, 2, 3]);
        assert.equal(receiptsStarted, twoReceivers ? 2 : 3);
        return released ? { identity: 1, epoch: 2 } : { busy: firstRooms };
      };
      const release = async (identity: number, epoch: number) => {
        if (identity === 1 && epoch === 1) released = true;
      };
      Object.assign(live.value.GUILD_MUSIC, { getByName: () => ({ lease, release }) });
      Object.assign(live.value.MUSIC_BOT, { getByName: () => ({
        launch: async ({ identity, qualification }: { identity: number; qualification: string }) => {
          assert.equal(qualification, "saturation");
          launched.push(identity);
        },
        receipt: async () => {
          assert.ok(launched.length >= 3);
          receiptsStarted++;
          return { status: 200, body: "fixture" };
        },
        stopAndConfirm: async () => confirmed,
      }) });
      Object.assign(live.value, { MUSIC_POOL_SIZE: "3", MUSIC_SMOKE_CHANNEL_ID: rooms.join(",") });
      const verdict = await smoke(post(KEY, twoReceivers ? "/smoke?receive=2" : "/smoke"), live.value);
      assert.equal(verdict.status, confirmed ? 200 : 502);
      assert.equal(overflow, confirmed ? 2 : 1);
      assert.deepEqual(launched, confirmed ? [1, 2, 3, 1] : [1, 2, 3]);
      if (confirmed) {
        const { sessions } = await verdict.json<{ sessions: { epoch: number; room: string; receipt?: string }[] }>();
        assert.deepEqual(sessions.map(({ epoch }) => epoch), [1, 1, 1, 2]);
        assert.deepEqual(sessions.map(({ room }) => room), rooms);
        assert.deepEqual(sessions.map(({ receipt }) => receipt),
          twoReceivers ? ["fixture", "fixture", undefined, undefined] : Array(4).fill("fixture"));
      } else {
        assert.deepEqual(await verdict.json(), { phase: "exit" });
      }
    }
  } finally {
    Reflect.deleteProperty(crypto.subtle, "timingSafeEqual");
  }
});
