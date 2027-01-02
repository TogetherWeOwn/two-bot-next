// A player is replaced and the first attempts to bring its queue back fail. Runs the real GuildMusic
// and MusicBot against the real player app, which the music-worker test starts for each launch.
// Only Discord, NNTune, storage, the clock and the container runtime are faked.
import assert from "node:assert/strict";
import { createHash, createHmac, generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { test, type TestContext } from "node:test";
import { forwardControl } from "../../src/music-bridge.ts";
import { MusicBot } from "../../src/music/bot.ts";
import { PLAY_ROUTE, SESSION_ROUTE } from "../../src/music/control.ts";
import { ENDED, GuildMusic, RESUME_SETTLE_MS, RESUME_STALE_MS, type MusicEnv } from "../../src/music/guild.ts";
import { interaction } from "../../src/music/interactions.ts";

const launchUrl = process.argv[2]!;
const GUILD = process.env.MUSIC_GUILD_ID!, CHANNEL = process.env.MUSIC_CHANNEL_ID!;
const APP = "400000000000000001", MESSAGE = "600000000000000001";
const HMAC = Buffer.alloc(32, 7);
const discordKey = generateKeyPairSync("ed25519");
const RETRY_MS = 10_000;
const FULL = 101; // One playing song and 100 waiting ones.
const SAVE_LIMIT = 256 * 1024;
const loopback = globalThis.fetch;
// The player reads the real clock, so deadlines set by the fake one must lie ahead of it.
let now = Date.now() + 3_600_000;
Date.now = () => now;

const song = (n: number) => `10000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
// Ten songs each, a member's limit.
const member = (n: number) => String(300000000000000001n + BigInt(Math.floor(n / 10)));

/** Time that the Worker's next question to Discord about a member's voice room takes. */
let voiceDelay = 0;
/** Letters in each text of the next live song. */
let letters = 0;
/** The ended card as Discord shows it. */
let card: object | undefined;
globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
  const url = String(input instanceof Request ? input.url : input);
  const track = /^https:\/\/api\.nntune\.com\/v1\/tracks\/(.+)$/.exec(url);
  if (track) return Response.json({ mbid: track[1], title: "Title", artist: "Artist", duration_ms: 60_000 });
  if (url === "https://api.nntune.com/v1/live-requests") {
    const text = "歌".repeat(letters);
    return Response.json({ status: "live", track: { id: JSON.parse(String(init!.body)).mbid, title: text, artist: text, album: text, art_url: text, duration_ms: 60_000 } });
  }
  const voice = /^https:\/\/discord\.com\/api\/v10\/guilds\/\d+\/voice-states\/(\d+)$/.exec(url);
  if (voice) {
    now += voiceDelay;
    voiceDelay = 0;
    return Response.json({ user_id: voice[1], channel_id: CHANNEL });
  }
  const messages = `https://discord.com/api/v10/channels/${CHANNEL}/messages`;
  if (url === "https://discord.com/api/v10/users/@me") return Response.json({ id: APP });
  if (url === messages) {
    card = { id: MESSAGE, channel_id: CHANNEL, author: { id: APP }, components: JSON.parse(String(init!.body)).components };
    return Response.json(card);
  }
  if (url === `${messages}/${MESSAGE}`) {
    if (init?.method === "DELETE") card = undefined;
    return init?.method === "DELETE" ? new Response(null, { status: 204 }) : Response.json(card);
  }
  // After it deleted the card, the Worker looks for copies.
  if (url.startsWith(`${messages}?`)) return Response.json([]);
  const bits = String((1n << 10n) | (1n << 16n) | (1n << 20n) | (1n << 31n));
  if (url === `https://discord.com/api/v10/channels/${CHANNEL}`) return Response.json({ guild_id: GUILD, permission_overwrites: [] });
  if (url === `https://discord.com/api/v10/guilds/${GUILD}`) return Response.json({ owner_id: "1", roles: [{ id: GUILD, permissions: bits }] });
  if (url.startsWith(`https://discord.com/api/v10/guilds/${GUILD}/members/`)) return Response.json({ roles: [] });
  throw Error(`unexpected fetch ${url}`);
}) as typeof fetch;

type Fault = "answer late" | "listeners unknown" | "player unreachable" | "answer lost" | "does not stop";

/** `older` players take only their first saved queue and answer 204 to every other, as main's did before this Worker.
 * A release starts the new Worker first, so it meets them until the new image is out. */
function room(older = false) {
  const db = new DatabaseSync(":memory:");
  const values = new Map<string, unknown>();
  const pending: Promise<unknown>[] = [];
  const settled = () => Promise.all(pending.splice(0));
  const told: string[] = [];
  const faults: Fault[] = [];
  const fails = (fault: Fault) => faults[0] === fault && !!faults.shift();
  let origin = "", marker = "", clicks = 0, arrive = () => {}, took = false;
  const container = {
    running: false,
    getTcpPort: () => ({ fetch: async (url: string, init: RequestInit) => {
      const restoring = url.endsWith("/restore");
      if (restoring && fails("player unreachable")) throw Error("player unreachable");
      const player = async (): Promise<Response> => {
        if (older && restoring && took) return new Response(null, { status: 204 });
        const { "x-music-saved": _, ...known } = init.headers as Record<string, string>;
        const answer = await loopback(url.replace("http://music", origin), older ? { ...init, headers: known } : init);
        if (restoring && answer.status === 204) took = true;
        if (!older || answer.status !== 200 || init.body !== '{"action":"status"}') return answer;
        const { restored: _new, ...told } = await answer.json<{ restored?: number[] }>();
        return Response.json(told);
      };
      const response = await player();
      if (restoring && fails("answer lost")) throw Error("answer lost");
      if (restoring && fails("answer late")) await new Promise<void>((resolve) => { arrive = resolve; });
      return response;
    } }),
  };
  const env = {
    MUSIC_GUILD_ID: GUILD, MUSIC_CONTROL_HMAC: HMAC.toString("hex"), MUSIC_POOL_SIZE: "1", MUSIC_BOT_TOKEN_1: "token-1",
    MUSIC_BOT_APP_1: APP, MUSIC_BOT_PUBKEY_1: Buffer.from(discordKey.publicKey.export({ format: "jwk" }).x!, "base64url").toString("hex"),
    NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com", NNTUNE_API_KEY: "ntk_fixture",
    TWO_BOT: { fetch: async ({ url }: Request) => url.endsWith("/humans-present")
      ? Response.json({ presence: fails("listeners unknown") ? "unverifiable" : "occupied" }) : new Response(null, { status: 404 }) },
    DISCORD_FOLLOWUPS: { deliverOutcome: async (_app: string, _token: string, text: string) => (told.push(text), "success") },
    GUILD_MUSIC: { idFromName: (name: string) => ({ name }), getByName: () => guild },
    MUSIC_BOT: { getByName: () => bot },
  } as unknown as MusicEnv;
  const bot = Object.assign(Object.create(MusicBot.prototype), {
    stopped: 0, env, renewActivityTimeout: () => {},
    ctx: { container, waitUntil: (work: Promise<unknown>) => pending.push(work), storage: {
      get: async (key: string) => values.get(key),
      put: async (key: string | Record<string, unknown>, value?: unknown) => {
        for (const [k, v] of Object.entries(typeof key === "string" ? { [key]: value } : key)) values.set(k, v);
      },
      delete: async (key: string) => values.delete(key),
    } },
    destroy: async () => { container.running = fails("does not stop"); },
    startAndWaitForPorts: async ({ startOptions }: { startOptions: { envVars: object } }) => {
      const launched = await loopback(launchUrl, { method: "POST", headers: { "content-type": "application/json" },
        body: JSON.stringify(startOptions.envVars) });
      origin = await launched.text();
      took = false;
      container.running = true;
    },
  }) as MusicBot;
  const guild = new GuildMusic({
    storage: {
      sql: { exec: (query: string, ...args: (string | number | null)[]) => {
        const rows = db.prepare(query).all(...args);
        return { toArray: () => rows, one: () => rows[0] };
      } },
      transactionSync: <T>(run: () => T) => run(), getAlarm: async () => null, setAlarm: async () => {},
    },
    id: { equals: (other: { name: string }) => other.name === GUILD },
  } as unknown as DurableObjectState, env);

  /** What two-bot reads: the status, or the kind of a 200. */
  const send = async (target: string, fields: object): Promise<number | string> => {
    const body = JSON.stringify({ guild_id: GUILD, channel_id: CHANNEL, ...fields });
    const nonce = randomBytes(16), at = Math.floor(now / 1000);
    const number = (value: number) => {
      const bytes = Buffer.alloc(8);
      bytes.writeBigUInt64BE(BigInt(value));
      return bytes;
    };
    const mac = createHmac("sha256", HMAC).update("two-music-control-v1\x01");
    for (const field of ["POST", target]) mac.update(number(Buffer.byteLength(field))).update(field);
    mac.update(createHash("sha256").update(body).digest()).update(number(at)).update(nonce);
    const request = new Request(`https://two-music.internal${target}`, { method: "POST", body, headers: {
      "x-music-timestamp": String(at), "x-music-nonce": nonce.toString("hex"), "x-music-signature": mac.digest("hex"),
    } });
    const response = await forwardControl(request, guild as unknown as Fetcher, "https://two-music.internal");
    return response.status === 200 ? (await response.json<{ kind: string }>()).kind : response.status;
  };
  const session = () => values.get("session") as { epoch: number; key: string; cardMarker: string } | undefined;
  const direct = (body: object) => loopback(`${origin}/control`, { method: "POST", body: JSON.stringify(body),
    headers: { "x-music-session": session()!.key, "x-music-command-expires": String(now + 5_000) } });
  const status = async () => await (await direct({ action: "status" })).json() as
    { current: string | null; upcoming: string[]; position_ms: number; queue_revision: number | null };
  const play = (n: number, fields = {}) =>
    send(PLAY_ROUTE, { member_id: member(n), recording_mbid: song(n), expires_at_ms: now + 50_000, ...fields });
  const press = (action: string, fields = {}) =>
    send(SESSION_ROUTE, { member_id: member(0), action, expires_at_ms: now + 5_000, ...fields });
  const wait = async (ms = RETRY_MS) => {
    now += ms;
    if (origin) await loopback(`${origin}/later`, { method: "POST", body: String(ms) });
    const { epoch } = session() ?? {};
    if (epoch) await guild.renew(1, epoch);
    await guild.alarm();
  };
  const waiting = () => db.prepare("SELECT 1 FROM resume WHERE due IS NOT NULL").all().length;
  /** Song numbers, the playing one first. */
  const queue = async () => {
    const { current, upcoming } = session() ? await status() : { current: null, upcoming: [] };
    return (current ? [current, ...upcoming] : upcoming).map((id) => Number(id.slice(-12)));
  };
  /** Hands the Worker a message of the current player. */
  const tell = async (path: "resume" | "card", message: string | RequestInit, status = 204) => {
    const { epoch, key } = session()!;
    const request = new Request(`http://music.internal/${path}`, { method: "POST", ...(typeof message === "string" ? { body: message } : message) });
    const response = path === "card" ? bot.publishCard(epoch, key, request) : bot.checkpoint(epoch, key, request);
    assert.equal((await response).status, status);
  };
  /** What the player hands the Worker for its replacement, as the player itself writes it. */
  const save = async () => {
    const response = await loopback(`${origin}/save`), holds = response.headers.get("x-music-holds");
    return { body: await response.text(), headers: older || holds === null ? {} : { "x-music-holds": holds } };
  };
  const replaced = async () => {
    await tell("resume", '"replaced"');
    await settled();
  };
  return { faults, play, press, wait, waiting, queue, tell, save, replaced,
    /** Players launched from now on are of this version. */
    upgrade: () => { older = false; },
    epoch: () => session()?.epoch,
    /** The late answer reaches the Worker. */
    arrive: () => arrive(),
    /** The player is replaced, as the real one does it. `change` damages its last save, and `status` is the Worker's answer to it. */
    end: async (change = (body: string) => body, status = 204) => {
      const step = (name: string) => loopback(`${origin}/${name}`, { method: "POST" });
      await step("replace");
      const { body, headers } = await save();
      await tell("resume", { body: change(body), headers }, status);
      await step("stop");
      await replaced();
    },
    /** The container exits without a last word. */
    exit: async (exitCode: number) => {
      container.running = false;
      await bot.onStop({ exitCode });
    },
    /** The player takes this step of its end. */
    ending: (step: "replace" | "stop") => loopback(`${origin}/${step}`, { method: "POST" }),
    /** The player's lease ends while the Worker handles the next press of an ended card. */
    endLeaseInPress: () => {
      now = Number(db.prepare("SELECT expires FROM slots").get()!.expires) - 500;
      voiceDelay = 1_000;
    },
    /** The playing song ends by itself. */
    finish: () => loopback(`${origin}/finish`, { method: "POST" }),
    /** The waiting songs in the player's save, each with its member. */
    requests: async () => (JSON.parse((await save()).body).queue.upcoming as { recording_mbid: string; requester: string }[])
      .map(({ recording_mbid, requester }) => `${requester}:${Number(recording_mbid.slice(-12))}`),
    position: async () => (await status()).position_ms,
    /** Retries until no saved queue waits, `most` times at most. */
    retry: async (most: number) => {
      for (let tries = 0; waiting(); tries++) {
        assert.ok(tries < most, `the saved queue still waits after ${most} retries`);
        await wait();
      }
    },
    /** A member presses a button of the ended card. Returns the replies Discord got. */
    click: async (action: string) => {
      const timestamp = String(Math.floor(now / 1000));
      const body = JSON.stringify({ id: String(700000000000000001n + BigInt(clicks++)), type: 3, application_id: APP, token: "token",
        guild_id: GUILD, channel: { id: CHANNEL }, message: { id: MESSAGE }, member: { user: { id: member(990) }, roles: [], permissions: "0" },
        data: { component_type: 2, custom_id: `twm:${marker}:4:${action}` } });
      const signature = sign(null, Buffer.from(timestamp + body), discordKey.privateKey).toString("hex");
      const response = await interaction(new Request("https://music.example/interactions/1", { method: "POST", body, headers: {
        "x-signature-ed25519": signature, "x-signature-timestamp": timestamp } }), env, { waitUntil: (work) => pending.push(work) });
      assert.deepEqual(await response.json(), { type: 6 });
      await settled();
      return told.splice(0);
    },
    /** Whether Discord still shows the ended card, once the Worker's due work is done. */
    shown: async () => (await wait(0), !!card),
    /** Autoplay picks a song, as the Worker commits it. */
    pick: async (n: number) => (await direct({ action: "commit_similar", queue_revision: (await status()).queue_revision,
      recording_mbid: song(n), duration_ms: 60_000 })).status,
    /** Fills a player with `count` songs, plays 42 s of the first and replaces the player, which leaves an ended card.
     * Returns its queue. */
    replace: async (count: number) => {
      for (let n = 0; n < count; n++) assert.equal(await play(n), 204);
      const saved = await queue();
      assert.equal(saved.length, count);
      assert.equal(await press("seek", { seconds: 42 }), 204);
      marker = session()!.cardMarker;
      const publish = (fields: object) => tell("card", JSON.stringify({ marker, fallback: null, ...fields,
        body: { components: [{ type: 2, custom_id: `twm:${marker}:4:restore` }] } }));
      await publish({ create: true });
      await tell("resume", await save());
      await publish({ create: false, restore: saved.slice(0, 10).map((n) => [song(n), 60_000]) });
      await replaced();
      return saved;
    },
  };
}

test("a full queue comes back whole at the first attempt, and a refusal says whether the queue is full", async () => {
  const { replace, wait, queue, position, play, press } = room();
  const saved = await replace(FULL);
  await wait(RESUME_SETTLE_MS);
  assert.deepEqual([await queue(), await position()], [saved, 42_000]);
  for (const place of [{}, { play_next: true }]) {
    assert.equal(await play(200, place), "queue_full");
    assert.equal(await play(50, place), "already_queued");
  }
  assert.equal(await press("skip"), 204);
  assert.equal(await play(200, { member_id: member(50) }), 409, "a member's own limit is not a full queue");
  assert.equal(await play(200), 204, "the skipped song's place is free");
  const next = await queue();
  assert.ok(next.includes(200));
  assert.deepEqual(next.filter((n) => n !== 200), saved.slice(1));
});

for (const fault of ["listeners unknown", "player unreachable", "answer lost"] as const) {
  test(`${fault}: a full queue comes back whole and a new song is refused`, async () => {
    const { faults, replace, wait, queue, position, play, waiting } = room();
    const saved = await replace(FULL);
    faults.push(fault);
    assert.equal(await play(200), "queue_full");
    assert.equal(waiting(), 1);
    for (let retry = 0; retry < 3; retry++) {
      await wait();
      assert.deepEqual([await queue(), await position(), waiting()], [saved, 42_000, 0]);
    }
  });

  test(`${fault}, three times: a new song that fits is kept with the whole queue`, async () => {
    const { faults, replace, wait, retry, queue, play, press } = room();
    const saved = await replace(FULL - 1);
    faults.push(fault, fault, fault);
    assert.equal(await play(200), 204);
    assert.equal(await play(201), "queue_full", "a second new song has no place");
    await retry(2);
    assert.equal(faults.length, 0);
    for (let again = 0; again < 3; again++) {
      const back = await queue();
      // With the answer lost, the queue was already back when the new song arrived.
      if (fault !== "answer lost") assert.equal(back[0], 200);
      assert.equal(back.length, FULL);
      assert.deepEqual(back.filter((n) => n !== 200), saved);
      await wait();
    }
    assert.equal(await play(201), "queue_full");
    assert.equal(await press("skip"), 204);
    assert.equal(await play(201), 204, "the skipped song's place is free");
  });

  test(`${fault}: the ended card's Restore can be pressed again until the queue is back, and then no more`, async () => {
    const { faults, replace, wait, queue, position, click, shown, waiting } = room();
    const saved = await replace(FULL);
    faults.push(fault);
    assert.deepEqual(await click("restore"), [`Bringing the queue back in <#${CHANNEL}>.`]);
    assert.deepEqual([waiting(), await shown(), await queue()], [1, true, fault === "answer lost" ? saved : []]);
    assert.deepEqual(await click("restore"), [`Bringing the queue back in <#${CHANNEL}>.`]);
    assert.deepEqual([waiting(), await shown(), await queue(), await position()], [0, false, saved, 42_000]);
    assert.deepEqual(await click("restore"), [ENDED]);
    await wait();
    assert.deepEqual(await queue(), saved);
  });
}

test("after a failed press of Restore, the next retry brings the queue back and removes the card", async () => {
  const { faults, replace, retry, queue, play, click, shown } = room();
  const saved = await replace(FULL - 1);
  faults.push("player unreachable", "player unreachable");
  assert.deepEqual(await click("restore"), [`Bringing the queue back in <#${CHANNEL}>.`]);
  assert.equal(await play(200), 204);
  assert.equal(await shown(), true);
  await retry(1);
  assert.deepEqual([await queue(), await shown()], [[200, ...saved], false]);
  assert.deepEqual(await click("restore"), [ENDED]);
  assert.deepEqual(await queue(), [200, ...saved]);
});

test("once the saved queue is too old, Restore adds the card's own songs or says that they do not fit", async () => {
  for (const full of [false, true]) {
    const { faults, replace, wait, waiting, queue, play, press, click, shown } = room();
    const saved = await replace(FULL);
    faults.push("listeners unknown");
    assert.deepEqual(await click("restore"), [`Bringing the queue back in <#${CHANNEL}>.`]);
    await wait(RESUME_STALE_MS);
    assert.deepEqual([waiting(), await shown(), await queue()], [0, true, []]);
    if (full) {
      for (let n = 200; n < 200 + FULL; n++) assert.equal(await play(n), 204);
      const playing = await queue();
      assert.deepEqual(await click("restore"), ["The queue is full, so nothing was added. Try again when a song ends."]);
      assert.deepEqual([await shown(), await queue()], [true, playing]);
      for (let n = 0; n < 10; n++) assert.equal(await press("skip"), 204);
    }
    const before = await queue();
    assert.deepEqual(await click("restore"), [`Restored 10 songs in <#${CHANNEL}>.`]);
    const after = await queue();
    assert.deepEqual(after.filter((n) => n < 200), saved.slice(0, 10));
    assert.deepEqual(after.filter((n) => n >= 200), before);
    assert.equal(await shown(), false);
    assert.deepEqual(await click("restore"), [ENDED]);
    assert.deepEqual(await queue(), after);
  }
});

for (const fault of [undefined, "player unreachable", "answer lost"] as const) {
  test(`the player's lease ends while Restore is pressed, and at the next player: ${fault ?? "no fault"}`, async () => {
    for (const count of [FULL, FULL - 1]) {
      const { faults, replace, wait, queue, play, waiting, epoch, endLeaseInPress, click, shown } = room();
      const saved = await replace(count);
      faults.push("player unreachable");
      await wait();
      assert.deepEqual([epoch(), waiting()], [2, 1]);
      endLeaseInPress();
      if (fault) faults.push(fault);
      const [told, played] = await Promise.all([click("restore"), play(200)]);
      assert.deepEqual([told, played], [[`Bringing the queue back in <#${CHANNEL}>.`], count === FULL ? "queue_full" : 204]);
      assert.deepEqual([epoch(), waiting(), await shown()], [3, fault ? 1 : 0, !!fault]);
      if (fault) assert.deepEqual(await click("restore"), [`Bringing the queue back in <#${CHANNEL}>.`]);
      const back = await queue();
      assert.deepEqual(back.filter((n) => n !== 200), saved);
      assert.equal(back.length, FULL);
      assert.deepEqual([waiting(), await shown(), await click("restore")], [0, false, [ENDED]]);
      assert.deepEqual(await queue(), back);
    }
  });
}

test("Restore adds no songs of its card in the place of a queue that only starts to wait during the press", async () => {
  const { faults, replace, wait, retry, queue, play, press, waiting, epoch, tell, save, replaced, endLeaseInPress, click, shown } = room();
  const cardSongs = (await replace(FULL)).slice(0, 10);
  await wait(RESUME_STALE_MS);
  assert.deepEqual([waiting(), await shown()], [0, true]);
  for (let n = 200; n < 200 + FULL; n++) assert.equal(await play(n), 204);
  const saved = await queue(), before = epoch()!;
  await tell("resume", await save());
  faults.push("does not stop");
  await replaced();
  assert.deepEqual([epoch(), waiting(), await shown()], [before, 0, true]);
  endLeaseInPress();
  assert.deepEqual(await click("restore"), ["The queue is full, so nothing was added. Try again when a song ends."]);
  assert.deepEqual([epoch(), waiting(), await shown(), await queue()], [before + 1, 1, true, []]);
  await retry(1);
  assert.deepEqual([await queue(), await shown()], [saved, true]);
  // The replacement recovered its own queue. The card still holds all ten refused songs.
  for (let n = 0; n < cardSongs.length; n++) assert.equal(await press("skip"), 204);
  const remaining = await queue();
  assert.deepEqual(await click("restore"), [`Restored 10 songs in <#${CHANNEL}>.`]);
  const after = await queue();
  assert.deepEqual(after.filter((n) => n >= 200), remaining);
  assert.deepEqual(after.filter((n) => n < 200), cardSongs);
  assert.equal(await shown(), false);
  assert.deepEqual(await click("restore"), [ENDED]);
  assert.deepEqual(await queue(), after);
});

for (const stopped of [false, true]) {
  const moment = stopped ? "once it stopped" : "from its last save on";
  test(`a player that is being replaced takes no saved queue and no new song, ${moment}`, async () => {
    const { faults, replace, wait, retry, queue, play, press, waiting, epoch, tell, save, replaced, ending, click, shown } = room();
    const saved = await replace(FULL);
    faults.push("player unreachable");
    await wait();
    await ending("replace");
    const last = await save();
    const stop = async () => { await tell("resume", last); await ending("stop"); };
    if (stopped) await stop();
    assert.deepEqual(await click("restore"), [`Bringing the queue back in <#${CHANNEL}>.`]);
    assert.equal(await play(200), 503);
    await wait();
    assert.equal(await press("pause"), 410);
    assert.deepEqual([epoch(), waiting(), await shown()], [2, 1, true]);
    if (!stopped) await stop();
    await replaced();
    await retry(2);
    assert.deepEqual([epoch(), await queue(), await shown()], [3, saved, false]);
  });

  test(`a second player with a song of its own is replaced too, Restore pressed ${moment}: every song comes back`, async () => {
    const { faults, replace, wait, retry, queue, play, epoch, tell, save, replaced, ending, click } = room();
    const saved = await replace(FULL - 1);
    faults.push("player unreachable");
    assert.equal(await play(200), 204);
    await ending("replace");
    const last = await save();
    const stop = async () => { await tell("resume", last); await ending("stop"); };
    if (stopped) await stop();
    await click("restore");
    if (!stopped) await stop();
    if (epoch() === 2) await replaced();
    await wait(RESUME_SETTLE_MS);
    await retry(1);
    assert.deepEqual(await queue(), [200, ...saved]);
  });

  for (const first of ["the newer", "the older"]) {
    test(`a second player with a song of its own is replaced too, Restore pressed ${moment}: both queues come back, ${first} first`, async () => {
      const { faults, replace, wait, queue, play, waiting, epoch, tell, save, replaced, ending, click, shown } = room();
      const saved = await replace(FULL - 1), bringing = [`Bringing the queue back in <#${CHANNEL}>.`];
      faults.push("player unreachable");
      assert.equal(await play(200), 204);
      await ending("replace");
      const last = await save();
      const stop = async () => { await tell("resume", last); await ending("stop"); };
      if (stopped) await stop();
      assert.deepEqual(await click("restore"), bringing);
      assert.equal(await play(201), 503);
      if (!stopped) await stop();
      await replaced();
      assert.deepEqual([epoch(), waiting(), await shown()], [undefined, 2, true]);
      if (first === "the newer") {
        await wait(RESUME_SETTLE_MS);
        assert.deepEqual([epoch(), waiting(), await shown(), await queue()], [3, 1, true, [200]]);
        faults.push("player unreachable");
        assert.equal(await play(201), "queue_full", "the older queue keeps its places");
        faults.push("answer lost");
        assert.deepEqual(await click("restore"), bringing);
        assert.deepEqual([waiting(), await shown(), await queue()], [1, true, [200, ...saved]]);
        assert.deepEqual(await click("restore"), bringing);
      } else {
        faults.push("answer lost", "answer lost");
        assert.deepEqual(await click("restore"), bringing);
        assert.deepEqual([epoch(), waiting(), await queue()], [3, 2, saved]);
        assert.equal(await play(201), "queue_full", "the newer queue keeps its place");
        assert.deepEqual([waiting(), await shown(), await queue()], [2, true, saved]);
        faults.push("answer lost");
        await wait(RESUME_SETTLE_MS);
        assert.deepEqual([waiting(), await queue()], [2, [...saved, 200]]);
        await wait();
      }
      const back = first === "the newer" ? [200, ...saved] : [...saved, 200];
      assert.deepEqual([waiting(), await shown(), await queue()], [0, false, back]);
      assert.equal(await play(201), "queue_full");
      assert.deepEqual(await click("restore"), [ENDED]);
      await wait();
      assert.deepEqual([epoch(), await queue()], [3, back]);
    });
  }
}

test("a second player had the queue back, but its answer was lost, and is replaced: its queue replaces the older save", async () => {
  const { faults, replace, wait, queue, play, press, waiting, epoch, tell, save, replaced, ending, click, shown } = room();
  await replace(FULL - 1);
  faults.push("answer lost");
  assert.equal(await play(200), 204);
  assert.equal(await press("skip"), 204);
  const live = await queue();
  assert.equal(live.length, FULL - 1);
  assert.equal(waiting(), 1);
  await ending("replace");
  await tell("resume", await save());
  await ending("stop");
  assert.deepEqual(await click("restore"), [`Bringing the queue back in <#${CHANNEL}>.`]);
  await replaced();
  assert.deepEqual([epoch(), waiting(), await shown()], [undefined, 1, true]);
  assert.deepEqual(await click("restore"), [`Bringing the queue back in <#${CHANNEL}>.`]);
  assert.deepEqual([waiting(), await shown(), await queue()], [0, false, live]);
  await wait();
  assert.deepEqual(await queue(), live);
});

// A third player takes both waiting queues and is replaced too, before the Worker heard that both came back.
for (const [lost, count] of [["both answers", 90], ["both answers", FULL - 1], ["the newer's answer", FULL - 1], ["the older's answer", FULL - 1]] as const) {
  for (const first of ["the newer", "the older"]) {
    test(`a third player has both queues, ${count + 1} songs, ${first} first, but ${lost} got lost, and is replaced: every song comes back once`, async () => {
      const { faults, replace, wait, retry, queue, play, press, waiting, epoch, end, click, shown } = room();
      const saved = await replace(count);
      faults.push("player unreachable");
      assert.equal(await play(0), 204, "the first song again, so it plays twice");
      await end();
      for (const which of first === "the newer" ? ["the newer", "the older"] : ["the older", "the newer"]) {
        if (lost === "both answers" || lost === `${which}'s answer`) faults.push("answer lost");
        await (which === "the newer" ? wait(RESUME_SETTLE_MS) : click("restore"));
      }
      // A queue whose return is known is given up when its player is replaced within a minute.
      for (let ms = 0; lost !== "both answers" && ms <= 60_000; ms += RETRY_MS) {
        faults.push("answer lost");
        await wait();
      }
      const both = first === "the newer" ? [0, ...saved] : [...saved, 0];
      assert.deepEqual([epoch(), faults.length, waiting(), await queue()], [3, 0, lost === "both answers" ? 2 : 1, both]);
      assert.equal(await press("skip"), 204);
      await end();
      const waits = [waiting(), await shown()];
      await retry(2);
      assert.deepEqual([epoch(), await queue()], [4, both.slice(1)]);
      assert.deepEqual(waits, [1, lost !== "the newer's answer"]);
      assert.deepEqual([await shown(), await click("restore")], [false, [ENDED]]);
      await wait();
      assert.deepEqual([epoch(), await queue()], [4, both.slice(1)]);
    });
  }
}

for (const first of ["the newer", "the older"]) {
  for (const fault of [undefined, "answer lost"] as const) {
    test(`an older player takes the fullest of two saved queues, ${first} due first, ${fault ?? "no fault"}: the other waits for the next player`, async () => {
      const { faults, replace, wait, retry, queue, play, waiting, epoch, end, upgrade } = room(true);
      const sorted = (songs: number[]) => songs.toSorted((a, b) => a - b);
      const saved = await replace(90);
      faults.push("player unreachable");
      assert.equal(await play(200), 204);
      await end();
      if (fault) faults.push(fault);
      await wait(first === "the newer" ? RESUME_SETTLE_MS : RETRY_MS);
      assert.deepEqual([epoch(), await queue()], [3, saved]);
      assert.equal(await play(201), 204);
      for (let ms = 0; ms <= 60_000; ms += RETRY_MS) await wait();
      assert.deepEqual([epoch(), waiting(), sorted(await queue())], [3, 1, sorted([...saved, 201])]);
      upgrade();
      await end();
      await retry(2);
      assert.equal(epoch(), 4);
      assert.deepEqual(sorted(await queue()), sorted([...saved, 200, 201]));
    });
  }
}

test("an older player takes no song in the place of a full queue that still waits", async () => {
  const { faults, replace, retry, queue, play, waiting } = room(true);
  const saved = await replace(FULL);
  faults.push("player unreachable");
  assert.equal(await play(200), "queue_full");
  assert.equal(waiting(), 1);
  await retry(2);
  assert.deepEqual(await queue(), saved);
});

for (const lost of ["the newer", "the older"]) {
  test(`only ${lost}'s answer got lost and the third player is replaced within a minute: the queue known to be back is given up, the other comes back once`, async () => {
    const { faults, replace, wait, retry, queue, play, waiting, epoch, end, click } = room();
    const saved = await replace(90);
    faults.push("player unreachable");
    assert.equal(await play(200), 204);
    await end();
    if (lost === "the newer") faults.push("answer lost");
    await wait(RESUME_SETTLE_MS);
    if (lost === "the older") faults.push("answer lost");
    await click("restore");
    assert.deepEqual([epoch(), waiting(), await queue()], [3, 1, [200, ...saved]]);
    await end();
    assert.equal(waiting(), 1);
    await retry(1);
    assert.deepEqual([epoch(), await queue()], [4, lost === "the newer" ? [200] : saved]);
  });
}

test("Restore is pressed twice while the retry runs, no answer arrives, and the player is replaced: every song comes back once", async () => {
  const { faults, replace, wait, retry, queue, play, waiting, epoch, end, click } = room();
  const saved = await replace(90);
  faults.push("player unreachable");
  assert.equal(await play(200), 204);
  await end();
  faults.push("answer lost", "answer lost");
  await Promise.all([click("restore"), wait(RESUME_SETTLE_MS), click("restore")]);
  faults.push("answer lost");
  await Promise.all([click("restore"), click("restore")]);
  const both = await queue();
  assert.deepEqual([epoch(), faults.length, waiting(), both.toSorted((a, b) => a - b)], [3, 0, 2, [...saved, 200].toSorted((a, b) => a - b)]);
  await end();
  await retry(2);
  assert.deepEqual([epoch(), await queue()], [4, both]);
});

test("a queue came back, its answer was lost, and its songs were all skipped: it does not come back to the next player", async () => {
  const { faults, replace, wait, queue, press, waiting, epoch, end, shown } = room();
  await replace(1);
  faults.push("answer lost");
  await wait(RESUME_SETTLE_MS);
  assert.deepEqual([epoch(), waiting(), await queue()], [2, 1, [0]]);
  assert.equal(await press("skip"), 204);
  await end();
  await wait();
  assert.deepEqual([epoch(), waiting(), await shown()], [undefined, 0, true]);
});

test("a player's last save is lost: what its save before that lacks comes back from the older save", async () => {
  const { faults, replace, wait, retry, queue, play, waiting, epoch, tell, save, replaced, ending, end, click } = room();
  const saved = await replace(90);
  faults.push("player unreachable");
  assert.equal(await play(200), 204);
  await end();
  faults.push("answer lost", "answer lost");
  await wait(RESUME_SETTLE_MS);
  await tell("resume", await save());
  await click("restore");
  assert.deepEqual([epoch(), waiting(), await queue()], [3, 2, [200, ...saved]]);
  await ending("replace");
  await ending("stop");
  await replaced();
  await wait(RESUME_SETTLE_MS);
  await retry(1);
  assert.deepEqual([epoch(), await queue()], [4, [200, ...saved]]);
});

for (const [exitCode, end] of [[0, "leaves without a word"], [1, "crashes"]] as const) {
  test(`a player had the queue back, but its answer was lost, and ${end}: every song comes back once`, async () => {
    const { faults, replace, wait, retry, queue, waiting, epoch, tell, save, exit } = room();
    const saved = await replace(FULL);
    faults.push("answer lost");
    await wait(RESUME_SETTLE_MS);
    await tell("resume", await save());
    await exit(exitCode);
    assert.equal(waiting(), 1);
    await retry(1);
    assert.deepEqual([epoch(), await queue()], [3, saved]);
  });
}

test("the answer arrives only after the player ended, and its last save is lost: every song comes back once", async () => {
  const { faults, replace, wait, retry, queue, waiting, epoch, replaced, ending, arrive } = room();
  const saved = await replace(FULL);
  faults.push("answer late");
  const attempt = wait(RESUME_SETTLE_MS);
  for (let tries = 0; faults.length; tries++) {
    assert.ok(tries < 400, "the player got no saved queue");
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  await ending("replace");
  await ending("stop");
  await replaced();
  arrive();
  await attempt;
  assert.equal(waiting(), 1);
  await retry(1);
  assert.deepEqual([epoch(), await queue()], [3, saved]);
});

test("Previous takes no place from a saved song", async () => {
  const { faults, replace, wait, queue, play, press } = room();
  const saved = await replace(FULL - 1);
  faults.push("listeners unknown", "listeners unknown");
  assert.equal(await play(200), 204);
  assert.equal(await press("skip"), 204);
  assert.equal(await play(201), 204);
  assert.equal(await press("previous"), 409);
  await wait();
  assert.deepEqual(await queue(), [201, ...saved]);
});

test("Previous gets the place back when the saved queue is too old to return, without a new request", async () => {
  const { faults, replace, wait, waiting, queue, play, press } = room();
  await replace(FULL - 1);
  faults.push(...Array<Fault>(RESUME_STALE_MS / RETRY_MS + 2).fill("listeners unknown"));
  assert.equal(await play(200), 204);
  assert.equal(await press("skip"), 204);
  assert.equal(await play(201), 204);
  for (let waited = RETRY_MS; waited < RESUME_STALE_MS; waited += RETRY_MS) {
    await wait();
    assert.deepEqual([waiting(), await press("previous")], [1, 409]);
  }
  await wait();
  assert.equal(waiting(), 0);
  await wait(60_000);
  assert.equal(await press("previous"), 204);
  assert.deepEqual(await queue(), [200, 201]);
});

test("an autoplay pick gives way only when the saved songs need its place", async () => {
  for (const count of [FULL, FULL - 1]) {
    const { faults, replace, wait, queue, position, play, press, pick } = room();
    const saved = await replace(count);
    faults.push("listeners unknown");
    // The request starts the player; where it was accepted, it is over before the pick.
    if (await play(200) === 204) assert.equal(await press("skip"), 204);
    assert.equal(await pick(300), 204);
    await wait();
    assert.deepEqual(await queue(), count === FULL ? saved : [300, ...saved]);
    assert.equal(await position(), count === FULL ? 42_000 : 0);
  }
});

/** The warnings since the last call. */
function warnings(t: TestContext) {
  const lines: unknown[][] = [];
  t.mock.method(console, "warn", (...line: unknown[]) => lines.push(line));
  return () => lines.splice(0).map((line) => (assert.equal(line.length, 1), JSON.parse(String(line[0]))));
}
const SAVE_REFUSED = { event: "music_save_refused", reason: "too_large" };
const RESTORE_REFUSED = { event: "music_restore_refused", reason: "malformed" };
const live = { live: true };
const damaged = (body: string) => body.replace(song(0), "not-a-recording");

test("a queue that came back is too large to save beside a new song, and its answer was lost: all 91 songs come back once", async (t) => {
  const warned = warnings(t);
  const { faults, play, wait, retry, queue, waiting, epoch, tell, save, end } = room();
  letters = 220;
  for (let n = 0; n < 90; n++) assert.equal(await play(n, live), "live_started");
  const saved = await queue(), older = await save();
  assert.ok(Buffer.byteLength(older.body) <= SAVE_LIMIT);
  await end();
  faults.push("player unreachable");
  letters = 1024;
  assert.equal(await play(200, live), "live_started");
  await tell("resume", await save());
  faults.push("answer lost");
  await wait();
  const all = [200, ...saved];
  assert.deepEqual([epoch(), waiting(), await queue(), warned()], [2, 1, all, []]);
  const both = await save();
  assert.ok(Buffer.byteLength(both.body) > SAVE_LIMIT);
  assert.deepEqual(both.headers, { "x-music-holds": `[${JSON.parse(older.body).opened_ms}]` });
  for (let again = 0; again < 3; again++) await tell("resume", both, 400);
  assert.deepEqual(warned(), [SAVE_REFUSED]);
  await end(undefined, 400);
  assert.deepEqual([waiting(), warned()], [2, []], "the list of a refused save settles nothing");
  faults.push("answer lost", "player unreachable");
  await wait(RESUME_SETTLE_MS);
  await retry(4);
  assert.deepEqual([epoch(), faults.length, await queue()], [3, 0, all]);
  await tell("resume", await save(), 400);
  assert.deepEqual(warned(), [SAVE_REFUSED], "the next player's refusal is logged too");
  await wait();
  assert.deepEqual(await queue(), all);
});

test("a song makes the save too large after one that holds the older queue was stored: the stored one comes back, once", async (t) => {
  const warned = warnings(t);
  const { faults, play, wait, retry, queue, waiting, epoch, tell, save, end } = room();
  letters = 220;
  for (let n = 0; n < 90; n++) assert.equal(await play(n, live), "live_started");
  const saved = await queue();
  await end();
  faults.push("answer lost");
  await wait(RESUME_SETTLE_MS);
  await tell("resume", await save());
  faults.push("answer lost");
  letters = 1024;
  assert.equal(await play(200, live), "live_started");
  const all = await queue();
  assert.deepEqual([waiting(), all.length, all.filter((n) => n !== 200), warned()], [1, 91, saved, []]);
  await end(undefined, 400);
  assert.deepEqual([waiting(), warned()], [1, [SAVE_REFUSED]]);
  await retry(1);
  assert.deepEqual([epoch(), await queue()], [3, saved]);
});

test("a full queue is refused with a 400: it is not sent again, its places are free, and the songs requested since stay", async (t) => {
  const warned = warnings(t);
  const { faults, play, wait, retry, queue, waiting, epoch, end } = room();
  for (let n = 0; n < FULL; n++) assert.equal(await play(n), 204);
  await end(damaged);
  faults.push("player unreachable");
  assert.equal(await play(200), "queue_full", "the saved queue keeps its places until it is refused");
  assert.deepEqual([waiting(), warned()], [1, []]);
  assert.equal(await play(200), 204);
  assert.deepEqual([epoch(), waiting(), warned()], [2, 0, [RESTORE_REFUSED]]);
  assert.equal(await play(201), 204);
  assert.equal(await play(201), "already_queued");
  faults.push("answer lost");
  for (let again = 0; again < 3; again++) await wait();
  assert.deepEqual([faults, await queue()], [["answer lost"], [200, 201]], "no restore was tried again");
  faults.length = 0;
  await end();
  await retry(1);
  assert.deepEqual([epoch(), await queue(), warned()], [3, [200, 201], []]);
});

for (const first of ["the damaged", "the good"] as const) {
  test(`two queues wait, ${first} one is sent first, and the damaged one gets a 400: the other 91 songs come back once`, async (t) => {
    const warned = warnings(t);
    const { faults, play, wait, queue, waiting, epoch, end } = room();
    for (let n = 100; n < 190; n++) assert.equal(await play(n), 204);
    const saved = await queue();
    await end();
    faults.push("player unreachable");
    assert.equal(await play(0), 204);
    await end(damaged);
    assert.deepEqual([epoch(), waiting(), warned()], [undefined, 2, []]);
    if (first === "the damaged") {
      await wait(RESUME_SETTLE_MS);
      assert.deepEqual([waiting(), await queue(), warned()], [1, [], [RESTORE_REFUSED]], "the good one still waits");
      faults.push("player unreachable");
      assert.equal(await play(300), 204);
      faults.push("answer lost");
      await wait();
      assert.deepEqual([waiting(), await queue()], [1, [300, ...saved]]);
    } else {
      assert.equal(await play(300), 204);
      assert.deepEqual([waiting(), warned()], [1, []], "the damaged one still waits");
      faults.push("answer lost");
      await wait();
      assert.deepEqual([waiting(), warned()], [1, []]);
    }
    const back = await queue();
    assert.deepEqual([back.length, back.filter((n) => n !== 300)], [91, saved]);
    for (let again = 0; again < 3; again++) await wait();
    assert.deepEqual([epoch(), waiting(), await queue(), warned()], [3, 0, back, first === "the damaged" ? [] : [RESTORE_REFUSED]]);
  });
}

test("a 400 that arrives after the player ended is asked once more: the save is refused and logged once, the new song stays", async (t) => {
  const warned = warnings(t);
  const { faults, play, wait, retry, queue, waiting, epoch, end, arrive } = room();
  for (let n = 0; n < 90; n++) assert.equal(await play(n), 204);
  await end(damaged);
  faults.push("player unreachable");
  assert.equal(await play(200), 204);
  faults.push("answer late");
  const attempt = wait();
  for (let tries = 0; faults.length; tries++) {
    assert.ok(tries < 400, "the player got no saved queue");
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  await end();
  arrive();
  await attempt;
  assert.deepEqual([waiting(), warned()], [2, []]);
  await retry(2);
  assert.deepEqual([epoch(), await queue(), warned()], [3, [200], [RESTORE_REFUSED]]);
  for (let again = 0; again < 3; again++) await wait();
  assert.deepEqual([await queue(), warned()], [[200], []]);
});

/** Asserts that no member waits twice for a song. */
const once = (requests: string[]) => assert.deepEqual(requests.filter((request, at) => requests.indexOf(request) !== at), []);
/** A queue that came back is given up when its player is replaced sooner. */
const SETTLED_MS = 60_001;
const OTHER = { member_id: member(980) };

test("a member asks again for a song of a queue that still waits: it waits once, through retries, Loop and Previous in a full room", async () => {
  const { faults, replace, wait, retry, queue, requests, finish, play, press, waiting, epoch, end } = room();
  const saved = await replace(FULL - 3);
  faults.push(...Array<Fault>(4).fill("player unreachable"));
  assert.equal(await play(200), 204);
  assert.equal(await play(5), 204, "the player does not know the saved song yet");
  assert.equal(await play(5, OTHER), 204);
  assert.equal(await play(5), "already_queued");
  const back = [200, 5, 5, ...saved.filter((n) => n !== 5)];
  faults.push("answer lost", "answer lost", "answer lost");
  for (let tries = 0; tries < 3; tries++) {
    await wait();
    assert.deepEqual([waiting(), await queue()], [1, back]);
    once(await requests());
  }
  await retry(1);
  assert.deepEqual([faults.length, await queue()], [0, back]);
  assert.deepEqual((await requests()).filter((request) => request.endsWith(":5")), [`${member(5)}:5`, `${member(980)}:5`]);

  assert.equal(await play(201), 204, "the repeat took no place");
  assert.equal(await play(202), "queue_full");
  // Members take turns, so both go in before a member's next song.
  const [zero, ...rest] = back.slice(3);
  assert.deepEqual(await queue(), [200, 5, 5, 201, zero, ...rest]);
  assert.equal(await press("loop", { mode: "queue" }), 204);
  await finish();
  const looped = [5, 5, 201, zero, 200, ...rest];
  assert.deepEqual(await queue(), looped);
  assert.equal(await press("previous"), 409, "Previous needs a free place");
  assert.deepEqual(await queue(), looped);
  assert.equal(await press("skip"), 204);
  assert.equal(await press("previous"), 204);
  assert.deepEqual(await queue(), looped, "Previous brings the skipped song back in front");
  for (let ends = 0; ends < 2 * FULL; ends++) {
    await finish();
    const now = await requests();
    assert.equal(now.length, FULL - 1);
    once(now);
  }
  const before = await queue();
  await wait(SETTLED_MS);
  await end();
  await retry(2);
  assert.deepEqual([epoch(), await queue()], [3, before]);
  once(await requests());
});

for (const first of ["the newer", "the older"] as const) {
  test(`two saved queues hold the same member's song and both answers get lost, ${first} first: it waits once and the room can still be filled`, async () => {
    const { faults, replace, wait, retry, queue, requests, play, press, epoch, waiting, end, click } = room();
    const saved = await replace(FULL - 2);
    faults.push("player unreachable", "player unreachable");
    assert.equal(await play(200), 204);
    assert.equal(await play(5), 204);
    await end();
    for (const which of first === "the newer" ? ["the newer", "the older"] : ["the older", "the newer"]) {
      faults.push("answer lost");
      await (which === "the newer" ? wait(RESUME_SETTLE_MS) : click("restore"));
    }
    const all = first === "the newer" ? [200, 5, ...saved.filter((n) => n !== 5)] : [...saved, 200];
    assert.deepEqual([epoch(), faults.length, waiting(), await queue()], [3, 0, 2, all]);
    once(await requests());
    assert.equal(await press("loop", { mode: "queue" }), 204);
    assert.equal(await press("skip"), 204);
    assert.equal(await press("previous"), 204);
    assert.deepEqual(await queue(), all);
    await retry(2);
    assert.deepEqual(await queue(), all);
    assert.equal(await play(201), 204);
    assert.equal(await play(202), "queue_full");
    const full = await queue();
    await wait(SETTLED_MS);
    await end();
    await retry(2);
    assert.deepEqual([epoch(), await queue()], [4, full]);
    once(await requests());
  });
}

test("a member's repeat came back, and Loop and Previous are used while the save is too large: one log line, and the next player has every song once", async (t) => {
  const warned = warnings(t);
  const { faults, play, press, finish, wait, retry, queue, requests, waiting, epoch, tell, save, end } = room();
  letters = 220;
  for (let n = 0; n < 90; n++) assert.equal(await play(n, live), "live_started");
  const saved = await queue();
  await end();
  faults.push("player unreachable", "player unreachable");
  letters = 1024;
  assert.equal(await play(200, live), "live_started");
  assert.equal(await play(5, live), "live_started");
  await tell("resume", await save());
  faults.push("answer lost");
  await wait();
  const all = [200, 5, ...saved.filter((n) => n !== 5)];
  assert.deepEqual([await queue(), warned()], [all, []]);
  const refuse = async () => tell("resume", await save(), 400);
  await refuse();
  assert.equal(await press("loop", { mode: "queue" }), 204);
  await refuse();
  assert.equal(await press("previous"), 409, "nothing played before");
  await refuse();
  once(await requests());
  assert.deepEqual(warned(), [SAVE_REFUSED]);
  await end(undefined, 400);
  assert.deepEqual([waiting(), warned()], [2, []]);
  faults.push("answer lost", "player unreachable");
  await wait(RESUME_SETTLE_MS);
  await retry(4);
  assert.deepEqual([epoch(), await queue()], [3, all]);
  await refuse();
  assert.deepEqual(warned(), [SAVE_REFUSED]);
  assert.equal(await press("loop", { mode: "queue" }), 204);
  await finish();
  assert.equal(await press("previous"), 204);
  assert.deepEqual(await queue(), all);
  await finish();
  await finish();
  assert.equal(await press("previous"), 204);
  assert.deepEqual(await queue(), [5, 200, ...all.slice(2)]);
  once(await requests());
  // Both new songs played and lost their long details, so the save fits again.
  await tell("resume", await save());
  assert.deepEqual(warned(), []);
});

test("a refused queue held a song its member asked for again: one log line, and Loop and Previous keep the live copy", async (t) => {
  const warned = warnings(t);
  const { faults, play, press, finish, wait, retry, queue, requests, epoch, waiting, end } = room();
  for (let n = 0; n < FULL - 2; n++) assert.equal(await play(n), 204);
  await end(damaged);
  faults.push("player unreachable", "player unreachable");
  assert.equal(await play(200), 204);
  assert.equal(await play(5), 204);
  await wait();
  assert.deepEqual([waiting(), await queue(), warned()], [0, [200, 5], [RESTORE_REFUSED]]);
  assert.equal(await press("loop", { mode: "queue" }), 204);
  await finish();
  assert.equal(await play(5), 204, "a member can ask again for the playing song");
  await finish();
  assert.deepEqual([await queue(), await requests()], [[200, 5], [`${member(5)}:5`]]);
  assert.equal(await press("previous"), 204);
  assert.deepEqual([await queue(), await requests()], [[5, 200, 5], [`${member(200)}:200`, `${member(5)}:5`]]);
  await wait();
  await end();
  await retry(1);
  assert.deepEqual([epoch(), await queue(), warned()], [3, [5, 200, 5], []]);
});

for (const [kind, corrupt] of [
  ["bad recording", damaged],
  ["malformed json", (body: string) => JSON.stringify({ ...JSON.parse(body), paused: "broken" })],
] as const) {
  test(`Previous works right after a full saved queue is permanently refused (${kind})`, async (t) => {
    const warned = warnings(t);
    const { faults, play, press, wait, queue, waiting, end } = room();
    for (let n = 0; n < FULL - 1; n++) assert.equal(await play(n), 204);
    await end(corrupt);
    faults.push("player unreachable", "player unreachable");
    assert.equal(await play(200), 204);
    assert.equal(await press("skip"), 204);
    assert.equal(await play(201), 204);
    await wait();
    assert.deepEqual([waiting(), await queue(), warned()], [0, [201], [RESTORE_REFUSED]]);
    assert.equal(await press("previous"), 204);
    assert.deepEqual(await queue(), [200, 201]);
  });
}

test("an older player takes the fullest of two saved queues and is replaced right away: the upgrade brings all nine songs back", async () => {
  const { faults, replace, wait, retry, queue, play, waiting, epoch, end, upgrade } = room(true);
  const saved = await replace(8);
  faults.push("player unreachable");
  assert.equal(await play(200), 204);
  await end();
  await wait(RESUME_SETTLE_MS);
  assert.deepEqual([epoch(), waiting(), await queue()], [3, 1, saved]);
  await end();
  upgrade();
  await retry(2);
  const back = await queue();
  assert.deepEqual([epoch(), waiting(), back.toSorted((a, b) => a - b)], [4, 0, [...saved, 200]]);
});
