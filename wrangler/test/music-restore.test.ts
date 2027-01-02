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

/** An ended card holding `count` songs, on a synthetic Discord that keeps the card's message until something deletes it. */
async function endedCard(t: TestContext, pool = 1, count = 5) {
  const discord = { guild: GUILD, voice: { [MEMBER]: ROOM, [OTHER]: ROOM } as Record<string, string | null>,
    overwrites: {} as Record<string, ReturnType<typeof deny>[]> };
  const sim = musicRooms(t, discord, SONGS, pool);
  assert.equal(await sim.play(MEMBER, ROOM, SONGS[0]!), 204);
  await sim.press(MEMBER, ROOM, "pause");
  const { marker } = sim.players.get(1)!;
  sim.db.prepare("UPDATE cards SET restore = ? WHERE marker = ?").run(JSON.stringify(SONGS.slice(0, count).map((song) => [song, MINUTE])), marker);
  await sim.bots.get(1)!.exit(0);

  /** Every song a player was given, in order: those already played, then the queue. */
  const given = (identity = 1) => { const player = sim.players.get(identity); return player ? [...player.played, ...player.queue] : []; };
  /** What fails while it is set: Discord answers 429, the player can't be reached, its queue is full, or it takes the song and its answer is lost. */
  const fault: { kind?: "discord" | "player" | "full" | "answer" | undefined; at: number; hits: number; during?: (() => Promise<unknown>) | undefined } = { at: 2, hits: 0 };
  /** The member loses the right to use music just before the `check`th permission read for the song after `at` songs. */
  const revoke: { at: number; check: number } = { at: -1, check: 0 };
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
    if (path === `/channels/${ROOM}` && given().length === revoke.at && --revoke.check === 0) discord.overwrites[ROOM] = [deny(MEMBER, 1)];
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
    if (await struck("full")) return new Response(null, { status: 409, headers: { "x-music-enqueue-result": "queue_full" } });
    const lost = await struck("answer");
    const answer = await port().fetch(url, init);
    if (lost) throw new Error("synthetic: the player took the song, but its answer was lost");
    return answer;
  } });

  let presses = 0;
  const press = (action: "restore" | "join" | "autoplay") => sim.music.press({ id: `r${++presses}`, until: sim.time.now + MINUTE, identity: 1, guild: GUILD, channel: ROOM,
    message: CARD, user: MEMBER, roles: [], permissions: action === "autoplay" ? "32" : "0", customId: `twm:${marker}:1:${action}` });
  const restore = () => press("restore");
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
  const newCard = async () => {
    const current = epoch(), replacement = "zyxwvutsrq9876543210";
    if (!await sim.music.cardBegin(1, current, replacement)) return false;
    await sim.music.cardSettled(1, current, replacement, "800000000000000002");
    return true;
  };
  return { sim, discord, given, press, restore, interrupt, fault, revoke, newCard, epoch, shown: () => posted };
}

/** Let the real Join finish but interrupt GuildMusic before it receives the result. `before` runs between the two. */
async function restartDuringJoin(run: Awaited<ReturnType<typeof endedCard>>, action: "join" | "autoplay", before?: () => Promise<unknown>) {
  const { sim, press } = run;
  const { bot } = sim.bots.get(1)!;
  const join = bot.join.bind(bot);
  const answer = Promise.withResolvers<Awaited<ReturnType<typeof join>>>();
  bot.join = (...args) => new Promise(() => answer.resolve(join(...args)));
  void press(action);
  const status = await answer.promise;
  bot.join = join;
  await before?.();
  sim.restart();
  return status;
}

for (const action of ["join", "autoplay"] as const) {
  test(`an interrupted ${action} does not protect an untouched restore from a replacement card`, async (t) => {
    const run = await endedCard(t, 1, 3);
    const { sim, newCard, restore, given } = run;
    assert.equal(await restartDuringJoin(run, action), 204);
    assert.equal(await sim.play(OTHER, ROOM, SONGS[4]!), 204);
    assert.equal(await newCard(), true);
    assert.deepEqual([await restore(), given()], [ENDED, [SONGS[4]]]);
  });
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
  assert.match(String(await interrupt("full")), /The queue is full/);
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

for (const action of ["join", "autoplay"] as const) {
  test(`a failed ${action} beside a delivered card keeps the two songs still waiting for Restore`, async (t) => {
    const { sim, given, press, restore, interrupt, newCard } = await endedCard(t);
    assert.deepEqual(await interrupt("full", { at: 3 }), restored("3 songs", " Press Restore Queue again for the other 2."));
    assert.equal(await newCard(), true);

    const fixture = globalThis.fetch;
    let reads = 0;
    t.mock.method(globalThis, "fetch", async (input: string | URL, init?: RequestInit) => {
      if (String(input).endsWith(`/channels/${ROOM}`) && ++reads === 2) return new Response(null, { status: 429 });
      return fixture(input, init);
    });
    assert.equal(await press(action), UNAVAILABLE);
    assert.equal(reads, 2);
    assert.deepEqual(given(), SONGS.slice(0, 3));
    await sim.music.alarm();
    assert.deepEqual([await restore(), given()], [restored("2 songs"), SONGS]);
    assert.deepEqual([await restore(), given()], [ENDED, SONGS]);
  });
}

test("a part-restored card keeps the rest when a later player posts its card", async (t) => {
  const { sim, given, restore, interrupt, newCard } = await endedCard(t);
  await interrupt();
  await sim.bots.get(1)!.exit(0);
  assert.equal(await sim.play(OTHER, ROOM, SONGS[1]!), 204);
  assert.equal(await newCard(), true);
  assert.deepEqual([await restore(), given()], [restored("3 songs"), SONGS.slice(1)]);
});

for (const timing of ["already denied", "queue becomes due during metadata", "access revoked during metadata"] as const) {
  test(`a refused play on an existing slot leaves the saved queue untouched: ${timing}`, async (t) => {
    const { sim, discord, interrupt, epoch } = await endedCard(t);
    await interrupt();
    await sim.music.saveResume(1, epoch(), JSON.stringify({ opened_ms: 1, queue: { current: { recording_mbid: SONGS[0] }, upcoming: [] } }));
    await sim.music.interruptResume(1, epoch());
    await sim.bots.get(1)!.exit(0);
    await sim.music.lease(GUILD, ROOM);
    const saved = () => sim.db.prepare("SELECT * FROM resume WHERE due IS NOT NULL").all();
    const before = saved();
    assert.equal(before.length, 1);
    const revoke = () => { discord.overwrites[ROOM] = [deny(OTHER, 1, 1n << 20n)]; };
    if (timing === "access revoked during metadata") {
      sim.hooks.reading = async () => { revoke(); };
    } else {
      revoke();
    }
    if (timing === "queue becomes due during metadata") {
      sim.db.prepare("UPDATE resume SET due = NULL").run();
      sim.hooks.reading = async () => { sim.db.prepare("UPDATE resume SET due = ?").run(before[0]!.due); };
    }
    let attempts = 0;
    Object.assign((sim.music as unknown as { env: object }).env, { TWO_BOT: { fetch: async () => {
      attempts++;
      return Response.json({ presence: "occupied" });
    } } });
    const reads = sim.reads.length;
    assert.equal(await sim.play(OTHER, ROOM, SONGS[3]!), 403);
    assert.equal(sim.reads.length - reads, timing === "already denied" ? 0 : 1);
    assert.equal(attempts, 0);
    assert.deepEqual(saved(), before);
  });
}

test("a part-restored card keeps the rest while its replaced player's queue comes back", async (t) => {
  const { sim, given, restore, interrupt, epoch } = await endedCard(t);
  Object.assign((sim.music as unknown as { env: object }).env, { TWO_BOT: { fetch: async () => Response.json({ presence: "occupied" }) } });
  await interrupt();
  const saved = { opened_ms: 1, queue: { current: { recording_mbid: SONGS[0] }, upcoming: [{ recording_mbid: SONGS[1] }] } };
  await sim.music.saveResume(1, epoch(), JSON.stringify(saved));
  await sim.music.interruptResume(1, epoch());
  await sim.bots.get(1)!.exit(0);
  assert.equal(sim.db.prepare("SELECT count(*) AS n FROM resume WHERE due IS NOT NULL").get()!.n, 1, "the queue waits to come back");
  // The synthetic player takes the saved queue without playing it, so only the rest is counted here.
  assert.deepEqual([await restore(), given()], [restored("3 songs"), SONGS.slice(2)]);
  assert.equal(sim.db.prepare("SELECT count(*) AS n FROM resume WHERE due IS NOT NULL").get()!.n, 0, "the queue came back first");
});

test("a card nobody pressed goes when another member starts music in the room", async (t) => {
  const { sim, given, restore, newCard } = await endedCard(t);
  assert.equal(await sim.play(OTHER, ROOM, SONGS[1]!), 204);
  assert.equal(await newCard(), true);
  assert.deepEqual([await restore(), given()], [ENDED, [SONGS[1]]]);
});

for (const accepted of [0, 1, 2]) for (const [check, name] of [[1, "first"], [2, "last"]] as const) {
  test(`a member who loses permission at the ${name} check for song ${accepted + 1} of 3 gets only the rest later`, async (t) => {
    const { discord, given, restore, revoke } = await endedCard(t, 1, 3);
    // Before the first song, the press and the lease each read the room once themselves.
    Object.assign(revoke, { at: accepted, check: accepted ? check : check + 2 });
    const rest = accepted === 1 ? " Press Restore Queue again for the other 2." : " Press Restore Queue again for the last one.";
    assert.deepEqual([await restore(), given()],
      [accepted ? restored(accepted === 1 ? "1 song" : "2 songs", rest) : UNAVAILABLE, SONGS.slice(0, accepted)]);
    assert.equal(discord.overwrites[ROOM]?.length, 1, "the permission went during the press");
    await restore();
    assert.deepEqual(given(), SONGS.slice(0, accepted), "a press without permission adds nothing");
    discord.overwrites = {};
    assert.deepEqual([await restore(), given()], [restored(["3 songs", "2 songs", "1 song"][accepted]!), SONGS.slice(0, 3)]);
    assert.deepEqual([await restore(), given()], [ENDED, SONGS.slice(0, 3)]);
  });
}

for (const accepted of [0, 1, 2]) {
  test(`a Worker restart after ${accepted} of 3 songs leaves only the rest on the card`, async (t) => {
    const { sim, given, restore, interrupt, fault, newCard } = await endedCard(t, 1, 3);
    const restarted = Promise.withResolvers<void>();
    // The old Worker never gets past this song.
    void interrupt("player", { at: accepted, during: () => (restarted.resolve(), new Promise(() => {})) });
    await restarted.promise;
    fault.kind = undefined;
    sim.restart();
    if (accepted) assert.equal(await newCard(), true);
    await sim.music.alarm();
    assert.deepEqual([await restore(), given()], [restored(["3 songs", "2 songs", "1 song"][accepted]!), SONGS.slice(0, 3)]);
    assert.deepEqual([await restore(), given()], [ENDED, SONGS.slice(0, 3)]);
  });
}

test("a second press while the first is still adding songs adds nothing", async (t) => {
  const { given, restore, interrupt, fault } = await endedCard(t);
  let second: unknown;
  await interrupt("discord", { during: async () => {
    fault.kind = undefined;
    second = await restore();
  } });
  assert.deepEqual([second, given()], [ENDED, SONGS.slice(0, 2)]);
  assert.deepEqual([await restore(), given()], [restored("3 songs"), SONGS]);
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

test("a restart after an interrupted Join retires the old card when the new one is already posted", async (t) => {
  const run = await endedCard(t, 1, 3), { sim, newCard, restore, given, shown } = run;
  assert.equal(await restartDuringJoin(run, "join", async () => {
    assert.ok(await newCard());
  }), 204);
  assert.equal(await sim.play(OTHER, ROOM, SONGS[4]!), 204);
  assert.deepEqual([await restore(), given()], [ENDED, [SONGS[4]]]);
  await sim.music.alarm();
  assert.equal(shown(), false, "the old card is deleted");
});

test("a Join cut off by a restart before any new card leaves the old card's songs to restore", async (t) => {
  const card = await endedCard(t, 1, 3);
  assert.equal(await restartDuringJoin(card, "join"), 204);
  assert.deepEqual(await card.restore(), restored("3 songs"));
});

test("a Start Autoplay cut off by a restart leaves radio on only if the player took the Join", async (t) => {
  for (const was of ["off", "similar", "radio"] as const) for (const refused of [true, false]) {
    await t.test(`${was}, ${refused ? "refused" : "joined"}`, async (t) => {
      const card = await endedCard(t), { sim, discord } = card;
      await sim.music.updateSettings(GUILD, { autoplay_mode: was });
      if (refused) sim.hooks.starting = () => { discord.overwrites[ROOM] = [deny(MEMBER, 1)]; };
      assert.equal(await restartDuringJoin(card, "autoplay"), refused ? 403 : 204);
      assert.equal((await sim.music.settings()).autoplay_mode, refused ? was : "radio");
    });
  }
});

test("a confirmed staff choice wins while Start Autoplay waits for Discord", async (t) => {
  for (const was of ["similar", "off"] as const) {
    for (const [path, nth] of [[`/voice-states/${MEMBER}`, 1], [`/channels/${ROOM}`, 1], [`/channels/${ROOM}`, 2]] as const) {
      await t.test(`from ${was}, during ${path} read ${nth}`, async (t) => {
        const { sim, press } = await endedCard(t);
        await sim.music.updateSettings(GUILD, { autoplay_mode: was });
        const fixture = globalThis.fetch;
        let reads = 0;
        let confirmed: Response | undefined;
        t.mock.method(globalThis, "fetch", async (input: string | URL, init?: RequestInit) => {
          if (String(input).endsWith(path) && ++reads === nth) confirmed = await sim.setAutoplay("off");
          return fixture(input, init);
        });
        const reply = await press("autoplay");
        assert.equal(confirmed?.status, 200);
        assert.equal((await confirmed!.json()).autoplay_mode, "off");
        assert.deepEqual(reply, { message: `Joined <#${ROOM}>. Add a song with \`/music play\`.` });
        sim.restart();
        assert.equal((await sim.music.settings()).autoplay_mode, "off");
      });
    }
  }
});

test("Start Autoplay turns radio on for no room while its player starts, and keeps what staff choose meanwhile", async (t) => {
  for (const [was, choice] of [["off"], ["similar", "off"], ["off", "similar"], ["off", "off"], ["similar", "similar"]] as const) await t.test(`${was}, staff choose ${choice ?? "nothing"}`, async (t) => {
    const { sim, press } = await endedCard(t);
    await sim.music.updateSettings(GUILD, { autoplay_mode: was });
    const mode = async () => (await sim.music.settings()).autoplay_mode, seen: string[] = [];
    const { bot } = sim.bots.get(1)!, up = bot.startAndWaitForPorts.bind(bot);
    bot.startAndWaitForPorts = (async (options: Parameters<typeof up>[0]) => {
      seen.push(await mode());
      if (choice) await sim.music.updateSettings(GUILD, { autoplay_mode: choice });
      await up(options);
    }) as typeof up;
    assert.deepEqual(await press("autoplay"), { message: choice ? `Joined <#${ROOM}>. Add a song with \`/music play\`.`
      : `Autoplay is on: playing members' favorites in <#${ROOM}>.` });
    assert.deepEqual([seen, await mode()], [[was], choice ?? "radio"]);
  });
});

test("a replacement player can ask for favorites while an older Join is waiting", { timeout: 5000 }, async (t) => {
  const { sim, press } = await endedCard(t);
  const started = Promise.withResolvers<void>(), finish = Promise.withResolvers<void>();
  sim.music.startAutoplay = async () => { started.resolve(); await finish.promise; };
  const joining = press("autoplay");
  await started.promise;
  const { bot, exit } = sim.bots.get(1)!;
  const old = sim.players.get(1)!.epoch;
  try {
    await exit(0);
    assert.equal(await sim.play(OTHER, ROOM, SONGS[2]!), 204);
    const { epoch, key } = sim.players.get(1)!;
    assert.ok(epoch > old);
    const revision = t.mock.method(sim.music, "autoplayRevision");
    await bot.confirmAutoplay(epoch, key, new Request("http://music/autoplay/candidates", { method: "POST" }));
    assert.equal(revision.mock.callCount(), 1);
  } finally {
    finish.resolve();
    await joining;
  }
});

test("a player that asks for favorites during a Start Autoplay is answered once radio is on", async (t) => {
  const { sim, press } = await endedCard(t);
  const { bot } = sim.bots.get(1)!, seen: (number | null)[] = [];
  const revision = sim.music.autoplayRevision.bind(sim.music);
  sim.music.autoplayRevision = (...args) => { const at = revision(...args); seen.push(at); return at; };
  let asked: Promise<Response> | undefined;
  const fixture = globalThis.fetch;
  // The player is up, and the member's last checks still run.
  sim.hooks.starting = () => {
    globalThis.fetch = (async (input: string | URL, init?: RequestInit) => {
      globalThis.fetch = fixture;
      await new Promise((resolve) => setImmediate(resolve));
      const { epoch, key } = sim.players.get(1)!;
      asked = bot.confirmAutoplay(epoch, key, new Request("http://music/autoplay/candidates", { method: "POST" }));
      return fixture(input, init);
    }) as typeof fetch;
  };
  await press("autoplay");
  assert.ok(asked);
  await asked;
  assert.deepEqual(seen, [1]);
});

for (const [answer, kept] of [["refused", false], ["lost", true], ["full", true]] as const) {
  // An empty player is full only while it keeps its places for a saved queue on its way.
  test(`a new player whose first song is ${answer} is ${kept ? "kept" : "freed"}`, async (t) => {
    const { sim } = await endedCard(t);
    const { container } = (sim.bots.get(1)!.bot as unknown as { ctx: { container: { getTcpPort: () => unknown } } }).ctx;
    container.getTcpPort = () => ({ fetch: async () => {
      if (answer === "lost") throw Error("synthetic: no answer");
      return answer === "full" ? new Response(null, { status: 409, headers: { "x-music-enqueue-result": "queue_full" } }) : new Response(null, { status: 408 });
    } });
    assert.equal(await sim.play(MEMBER, ROOM, SONGS[1]!), { refused: 408, lost: 503, full: "queue_full" }[answer]);
    await sim.settle();
    assert.deepEqual(sim.leases(), kept ? [ROOM] : []);
  });
}
