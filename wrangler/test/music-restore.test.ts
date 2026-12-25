import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { ENDED, ENDED_CARD_MS, UNAVAILABLE } from "../src/music/guild.ts";
import { deny } from "./fixtures/music-discord.ts";
import { musicRooms } from "./fixtures/music-rooms.ts";

const GUILD = "100000000000000001", ROOM = "200000000000000001", ELSEWHERE = "200000000000000002";
const MEMBER = "500000000000000001", OTHER = "500000000000000002";
const BOT = "700000000000000001", CARD = "800000000000000001", MINUTE = 60_000;
const SONGS = [1, 2, 3, 4, 5].map((n) => `10000000-0000-4000-8000-00000000000${n}`);
const restored = (songs: string, rest = "", room = ROOM) => ({ message: `Restored ${songs} in <#${room}>.${rest}` });
const OTHER_THREE = " Press Restore Queue again for the other 3.";

/** An ended card holding five songs, on a synthetic Discord that keeps the card's message until something deletes it. */
async function endedCard(t: TestContext, pool = 1) {
  const discord = { guild: GUILD, voice: { [MEMBER]: ROOM, [OTHER]: ROOM } as Record<string, string | null>,
    overwrites: {} as Record<string, ReturnType<typeof deny>[]> };
  const sim = musicRooms(t, discord, SONGS, pool);
  assert.equal(await sim.play(MEMBER, ROOM, SONGS[0]!), 204);
  await sim.press(MEMBER, ROOM, "pause");
  const { marker } = sim.players.get(1)!;
  sim.db.prepare("UPDATE cards SET restore = ? WHERE marker = ?").run(JSON.stringify(SONGS.map((song) => [song, MINUTE])), marker);
  await sim.bots.get(1)!.exit(0);

  /** Every song a player was given, in order: those already played, then the queue. */
  const given = (identity = 1) => { const player = sim.players.get(identity); return player ? [...player.played, ...player.queue] : []; };
  /** What fails while it is set: Discord answers 429, the player can't be reached, or it takes the song and its answer is lost. */
  const fault: { kind?: "discord" | "player" | "answer" | undefined; at: number; hits: number; during?: (() => Promise<unknown>) | undefined } = { at: 2, hits: 0 };
  const struck = async (kind: typeof fault.kind) => {
    if (fault.kind !== kind || given().length !== fault.at) return false;
    if (!fault.hits++) await fault.during?.();
    return true;
  };

  let posted = true;
  const message = { id: CARD, channel_id: ROOM, author: { id: BOT }, components: [{ type: 2, custom_id: `twm:${marker}:1:restore` }] };
  const messages = `/channels/${ROOM}/messages`;
  const fixture = globalThis.fetch;
  t.mock.method(globalThis, "fetch", async (input: string | URL, init?: RequestInit) => {
    const { origin, pathname } = new URL(String(input)), path = pathname.replace("/api/v10", "");
    if (origin !== "https://discord.com") return fixture(input, init);
    if (await struck("discord")) return new Response(null, { status: 429, headers: { "retry-after": "1" } });
    if (path === "/users/@me") return Response.json({ id: BOT });
    if (path === messages) return Response.json(posted ? [message] : []);
    if (path === `${messages}/${CARD}`) {
      if (!posted) return Response.json({ code: 10008 }, { status: 404 });
      if (init?.method !== "DELETE") return Response.json(message);
      posted = false;
      return new Response(null, { status: 204 });
    }
    return fixture(input, init);
  });

  // As the real queue does (queue.rs, has_pending_request): a song the member already has upcoming is refused, not one playing or finished.
  type Port = { fetch: (url: string, init: RequestInit) => Promise<Response> };
  const { container } = (sim.bots.get(1)!.bot as unknown as { ctx: { container: { getTcpPort: () => Port } } }).ctx;
  const port = container.getTcpPort;
  container.getTcpPort = () => ({ fetch: async (url, init) => {
    const command = JSON.parse(String(init.body));
    if (command.action !== "enqueue") return port().fetch(url, init);
    if (await struck("player")) throw new Error("synthetic: the player never got the song");
    if (sim.players.get(1)!.queue.slice(1).includes(command.recording_mbid)) {
      return new Response(null, { status: 200, headers: { "x-music-enqueue-result": "already_queued" } });
    }
    const lost = await struck("answer");
    const answer = await port().fetch(url, init);
    if (lost) throw new Error("synthetic: the player took the song, but its answer was lost");
    return answer;
  } });

  let presses = 0;
  const restore = () => sim.music.press({ id: `r${++presses}`, until: sim.time.now + MINUTE, identity: 1, guild: GUILD, channel: ROOM,
    message: CARD, user: MEMBER, roles: [], permissions: "0", customId: `twm:${marker}:1:restore` });
  /** A press that fails once `at` songs are in. `during` runs inside the press, at the failure. */
  const interrupt = async (kind: NonNullable<typeof fault.kind> = "discord", { at = 2, during }: { at?: number; during?: () => Promise<unknown> } = {}) => {
    Object.assign(fault, { kind, at, during, hits: 0 });
    const reply = await restore();
    fault.kind = undefined;
    assert.ok(fault.hits > 0, "the failure was injected");
    return reply;
  };
  const epoch = () => sim.players.get(1)!.epoch;
  /** The new player posts its own now-playing card, as it does once it has a song. */
  const newCard = () => sim.music.cardBegin(1, epoch(), "zyxwvutsrq9876543210");
  return { sim, discord, given, restore, interrupt, newCard, epoch, shown: () => posted };
}

for (const finished of [0, 1, 2]) {
  for (const kind of ["discord", "player"] as const) {
    test(`a restore stopped by the ${kind} after two songs brings back the other three once, with ${finished} finished meanwhile`, async (t) => {
      const { sim, given, restore, interrupt } = await endedCard(t);
      assert.deepEqual([await interrupt(kind), given()], [restored("2 songs", OTHER_THREE), SONGS.slice(0, 2)]);
      for (let skipped = 0; skipped < finished; skipped++) assert.equal(await sim.command(MEMBER, ROOM, "skip"), 204);
      assert.deepEqual([await restore(), given()], [restored("3 songs"), SONGS]);
      assert.deepEqual([await restore(), given(), sim.rooms()[ROOM]!.queue], [ENDED, SONGS, SONGS.slice(finished)]);
    });
  }
}

test("two retries at once bring back all five in order, once", async (t) => {
  const { given, restore, interrupt } = await endedCard(t);
  await interrupt();
  await Promise.all([restore(), restore()]);
  assert.deepEqual(given(), SONGS);
});

test("each interrupted retry keeps what is still missing", async (t) => {
  const { given, restore, interrupt, newCard } = await endedCard(t);
  await interrupt();
  await newCard();
  assert.equal(await interrupt("player"), UNAVAILABLE, "nothing was added beside the new player's card");
  assert.deepEqual(await interrupt("player", { at: 4 }), restored("2 songs", " Press Restore Queue again for the last one."));
  assert.deepEqual([await restore(), given()], [restored("1 song"), SONGS]);
});

for (const when of ["during", "after"] as const) {
  test(`the new player's own card appearing ${when} the interruption keeps the old card through cleanup until the retry`, async (t) => {
    const { sim, given, restore, interrupt, newCard, shown } = await endedCard(t);
    await interrupt("discord", when === "during" ? { during: newCard } : {});
    if (when === "after") assert.equal(await newCard(), true);
    await sim.music.alarm();
    assert.equal(shown(), true, "the old card is still there");
    assert.deepEqual([await restore(), given()], [restored("3 songs"), SONGS]);
    await sim.music.alarm();
    assert.deepEqual([shown(), given()], [false, SONGS], "the finished card is then cleaned up");
  });
}

test("a part-restored card goes when a later player, not the one it was filling, posts its card", async (t) => {
  const { sim, given, restore, interrupt, newCard } = await endedCard(t);
  await interrupt();
  await sim.bots.get(1)!.exit(0);
  assert.equal(await sim.play(OTHER, ROOM, SONGS[1]!), 204);
  assert.equal(await newCard(), true);
  assert.deepEqual([await restore(), given()], [ENDED, [SONGS[1]]]);
});

test("a retry interrupted in another room keeps the last songs beside the first room's new card", async (t) => {
  const { sim, discord, given, restore, interrupt, newCard } = await endedCard(t, 2);
  await interrupt();
  await newCard();
  discord.voice[MEMBER] = ELSEWHERE;
  const bot = sim.bots.get(2)!.bot, enqueue = bot.enqueue.bind(bot);
  bot.enqueue = async (...args) => given(2).length ? 503 : enqueue(...args);
  assert.deepEqual(await restore(), restored("1 song", " Press Restore Queue again for the other 2.", ELSEWHERE));
  bot.enqueue = enqueue;
  assert.deepEqual([await restore(), given(), given(2)], [restored("2 songs", "", ELSEWHERE), SONGS.slice(0, 2), SONGS.slice(2)]);
});

test("a retry whose last song had already arrived finishes the card", async (t) => {
  const { given, restore, interrupt } = await endedCard(t);
  assert.deepEqual(await interrupt("answer", { at: 4 }), restored("4 songs", " Press Restore Queue again for the last one."));
  assert.deepEqual([await restore(), given()], [{ message: `Those songs are already queued in <#${ROOM}>.` }, SONGS]);
  assert.equal(await restore(), ENDED);
});

test("a retry by a member who has lost permission or left adds nothing, and the songs stay", async (t) => {
  const { discord, given, restore, interrupt } = await endedCard(t);
  await interrupt();
  discord.overwrites[ROOM] = [deny(MEMBER, 1, 1n << 31n)];
  await restore();
  discord.overwrites = {};
  discord.voice[MEMBER] = null;
  await restore();
  assert.deepEqual(given(), SONGS.slice(0, 2));
  discord.voice[MEMBER] = ROOM;
  assert.deepEqual([await restore(), given()], [restored("3 songs"), SONGS]);
});

test("a restore that finishes brings back all five once, and its card is deleted", async (t) => {
  const { sim, given, restore, shown } = await endedCard(t);
  assert.deepEqual([await restore(), given()], [restored("5 songs"), SONGS]);
  assert.deepEqual([await restore(), given()], [ENDED, SONGS]);
  await sim.music.alarm();
  assert.deepEqual([shown(), given()], [false, SONGS]);
});

test("a restore that fails before the first song keeps all five", async (t) => {
  const { given, restore, interrupt } = await endedCard(t);
  assert.deepEqual([await interrupt("discord", { at: 0 }), given()], [UNAVAILABLE, []]);
  assert.deepEqual([await restore(), given()], [restored("5 songs"), SONGS]);
});

test("a part-restored card nobody retries is deleted when its ten minutes are up", async (t) => {
  const { sim, given, interrupt, epoch, shown } = await endedCard(t);
  await interrupt();
  for (let waited = 0; waited < ENDED_CARD_MS; waited += MINUTE) {
    assert.equal(shown(), true);
    sim.time.now += MINUTE;
    assert.equal(await sim.music.renew(1, epoch()), true, "the player stays up");
    await sim.music.alarm();
  }
  assert.deepEqual([shown(), given()], [false, SONGS.slice(0, 2)]);
});
