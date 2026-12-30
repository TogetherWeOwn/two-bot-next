import assert from "node:assert/strict";
import { test } from "node:test";
import { allow, deny, type Discord } from "./fixtures/music-discord.ts";
import { musicRooms } from "./fixtures/music-rooms.ts";
import { LEASE_MS, type MusicEnv, notListening, notPermitted, UNAVAILABLE } from "../src/music/guild.ts";

const GUILD = "100000000000000001";
const [LOUNGE, TEMPORARY, RESTRICTED, OUTSIDE] = ["200000000000000001", "200000000000000002", "200000000000000003", "900000000000000001"];
const [MEMBER, OTHER] = ["500000000000000001", "500000000000000002"];
const THIRD = "500000000000000003";
const REGULAR = "600000000000000001";
const sample = (n: number) => `10000000-0000-4000-8000-00000000000${n}`;
const [ONE, TWO, THREE, MISSING] = [sample(1), sample(2), sample(3), sample(9)];
const SAMPLES = [ONE, TWO, THREE];

// RESTRICTED is closed to everyone but the REGULAR role; OUTSIDE is another server's room.
const server = (voice: Discord["voice"]): Discord => ({
  guild: GUILD, voice, overwrites: { [RESTRICTED]: [deny(GUILD, 0), allow(REGULAR, 0)] }, elsewhere: { [OUTSIDE]: "100000000000000002" },
});

test("a start needs the member in the room and permission to use music there", async (t) => {
  for (const [name, room, at, discord, expected] of [
    ["active timeout", LOUNGE, LOUNGE, { timeout: { [MEMBER]: "2099-01-01T00:00:00Z" } }, 403],
    ["expired timeout", LOUNGE, LOUNGE, { timeout: { [MEMBER]: "2020-01-01T00:00:00Z" } }, 204],
    ["present, permitted", LOUNGE, LOUNGE, {}, 204],
    ["present, permitted, temporary room", TEMPORARY, TEMPORARY, {}, 204],
    ["present, permitted by role, restricted room", RESTRICTED, RESTRICTED, { roles: { [MEMBER]: [REGULAR] } }, 204],
    ["present, denied by the room", RESTRICTED, RESTRICTED, {}, 403],
    ["present, denied app commands only", LOUNGE, LOUNGE, { overwrites: { [LOUNGE]: [deny(MEMBER, 1, 1n << 31n)] } }, 403],
    ["absent, permitted", LOUNGE, null, {}, 403],
    ["in another room, permitted", LOUNGE, TEMPORARY, {}, 403],
    ["absent, denied", RESTRICTED, null, {}, 403],
    ["outside TWO, not in a TWO room", OUTSIDE, null, {}, 403],
    ["outside TWO, voice state claims the room", OUTSIDE, OUTSIDE, {}, 403],
  ] as const) {
    await t.test(name, async (t) => {
      const sim = musicRooms(t, { ...server({ [MEMBER]: at }), ...discord } as Discord, SAMPLES);
      assert.equal(await sim.play(MEMBER, room, ONE), expected);
      const started = expected === 204;
      assert.deepEqual(sim.rooms(), started ? { [room]: { identity: 1, epoch: 1, queue: [ONE], paused: false } } : {});
      assert.deepEqual([sim.launches, sim.leases()], started ? [[room], [room]] : [[], []], "a denied start takes no player");
      if (!started) assert.equal(await sim.play(MEMBER, room, ONE, { live: true }), expected);
      assert.equal(sim.reads.length, Number(started), "a denied start asks NNTune nothing");
    });
  }
});

test("a start that waits is denied once the member moves away or loses permission", async (t) => {
  for (const [name, change] of [
    ["moved", (discord: Discord) => { discord.voice[MEMBER] = TEMPORARY; }],
    ["left", (discord: Discord) => { discord.voice[MEMBER] = null; }],
    ["lost permission", (discord: Discord) => { discord.overwrites![LOUNGE] = [deny(MEMBER, 1)]; }],
  ] as const) {
    await t.test(name, async (t) => {
      const discord = server({ [MEMBER]: LOUNGE, [OTHER]: LOUNGE });
      const sim = musicRooms(t, discord, SAMPLES);
      sim.hooks.starting = () => change(discord);
      assert.equal(await sim.play(MEMBER, LOUNGE, ONE), 403);
      sim.hooks.starting = undefined;
      await sim.settle();
      assert.deepEqual([sim.launches, sim.leases(), sim.rooms()], [[LOUNGE], [], {}], "denied after the wait, and its unused player is freed");
      assert.equal(await sim.play(OTHER, LOUNGE, TWO), 204);
      assert.equal(await sim.play(MEMBER, LOUNGE, ONE), 403, "nor may it join a room already playing");
      assert.deepEqual(sim.rooms()[LOUNGE]!.queue, [TWO]);
    });
  }
});

test("two rooms keep their own audio, controls and players, and a full pool moves neither", async (t) => {
  const discord = server({ [MEMBER]: LOUNGE, [OTHER]: TEMPORARY, [THIRD]: RESTRICTED });
  discord.roles = { [THIRD]: [REGULAR] };
  const sim = musicRooms(t, discord, SAMPLES);
  const hear = () => [MEMBER, OTHER, THIRD].map(sim.hears);
  assert.equal(await sim.play(MEMBER, LOUNGE, ONE), 204);
  assert.equal(await sim.play(OTHER, TEMPORARY, TWO), 204);
  assert.equal(await sim.play(MEMBER, LOUNGE, THREE), 204);
  assert.deepEqual(hear(), [[ONE], [TWO], []]);

  const full = sim.rooms();
  assert.equal(await sim.play(THIRD, RESTRICTED, THREE), "pool_busy");
  assert.deepEqual([sim.rooms(), sim.launches], [full, [LOUNGE, TEMPORARY]]);

  const other = sim.rooms()[TEMPORARY];
  assert.equal(await sim.command(MEMBER, TEMPORARY, "skip"), 403, "a member controls only the room they are in");
  for (const [action, expected] of [["pause", []], ["resume", [ONE]], ["skip", [THREE]], ["stop", []]] as const) {
    assert.equal(await sim.command(MEMBER, LOUNGE, action), 204);
    assert.deepEqual(hear(), [expected, [TWO], []], action);
    assert.deepEqual(sim.rooms()[TEMPORARY], other, action);
  }
  assert.deepEqual(sim.commands(TEMPORARY), ["enqueue"]);
  assert.deepEqual(sim.leases(), [TEMPORARY]);
});

test("the player that would serve the room answers for it, and its refusal takes no player", async (t) => {
  // Player 1 plays elsewhere, so player 2 would serve LOUNGE. `blocked` is the one Discord shows nothing of LOUNGE.
  for (const [blocked, status, expected] of [[1, 403, 204], [2, 403, 503], [2, 429, 503], [2, 500, 503]] as const) {
    await t.test(`player ${blocked} gets ${status}`, async (t) => {
      const sim = musicRooms(t, server({ [MEMBER]: LOUNGE, [OTHER]: TEMPORARY }), SAMPLES);
      assert.equal(await sim.play(OTHER, TEMPORARY, ONE), 204);
      const before = sim.rooms(), fixture = globalThis.fetch;
      globalThis.fetch = (async (input: string | URL, init?: RequestInit) => {
        const hidden = String(input).endsWith(`/channels/${LOUNGE}`) || String(input).endsWith(`/voice-states/${MEMBER}`);
        return hidden && new Headers(init?.headers).get("authorization") === `Bot token-${blocked}`
          ? new Response(null, { status }) : fixture(input, init);
      }) as typeof fetch;
      assert.equal(await sim.play(MEMBER, LOUNGE, TWO), expected);
      const served = expected === 204;
      assert.deepEqual(sim.rooms(), served ? { ...before, [LOUNGE]: { identity: 2, epoch: 1, queue: [TWO], paused: false } } : before);
      assert.deepEqual([sim.launches, sim.leases()], served ? [[TEMPORARY, LOUNGE], [TEMPORARY, LOUNGE]] : [[TEMPORARY], [TEMPORARY]]);
    });
  }
});

function hideLounge(identity: number) {
  const fixture = globalThis.fetch;
  globalThis.fetch = (async (input: string | URL, init?: RequestInit) => {
    if (init?.method === "PATCH") return new Response(null, { status: 204 });
    if (String(input).endsWith(`/channels/${LOUNGE}`) && new Headers(init?.headers).get("authorization") === `Bot token-${identity}`) {
      return new Response(null, { status: 403 });
    }
    return fixture(input, init);
  }) as typeof fetch;
}

test("ended cards use the free player's access and leave it free on refusal", async (t) => {
  for (const action of ["join", "restore", "autoplay"]) for (const blocked of [1, 2]) {
    await t.test(`${action}, player ${blocked} cannot see the room`, async (t) => {
      const discord = server({ [MEMBER]: LOUNGE, [OTHER]: TEMPORARY, [THIRD]: RESTRICTED });
      discord.roles = { [THIRD]: [REGULAR] };
      const sim = musicRooms(t, discord, SAMPLES);
      const { music } = sim;
      const marker = "abcdefghij0123456789", message = "300000000000000001", customId = `twm:${marker}:4:${action}`;
      hideLounge(blocked);
      await music.lease(GUILD, TEMPORARY);
      await music.cardBegin(1, 1, marker);
      await music.cardSettled(1, 1, marker, message);
      const body = { components: [{ type: 2, custom_id: customId }] };
      assert.equal((await music.publishCard(1, 1, { marker, body, create: false, fallback: null, restore: [[ONE, 60_000]] })).status, 204);
      await music.release(1, 1);
      assert.equal(await sim.play(OTHER, TEMPORARY, TWO), 204);
      const press = (id: string) => music.press({ id, identity: 1, guild: GUILD, channel: TEMPORARY, message, user: MEMBER,
        roles: [], permissions: "32", customId, until: Date.now() + 10_000 });
      if (blocked === 1) {
        const last = await music.lease(GUILD, RESTRICTED);
        assert.ok("identity" in last);
        assert.equal(await sim.play(MEMBER, LOUNGE, ONE), "pool_busy");
        assert.equal(await sim.play(MEMBER, LOUNGE, ONE, { live: true }), "pool_busy");
        assert.equal(await press("1"), "Every music player is in use right now.");
        await music.release(last.identity, last.epoch);
      }
      const reply = await press("2");
      if (blocked === 1) {
        assert.deepEqual(sim.commands(LOUNGE), [action === "restore" ? "enqueue" : "join"]);
        assert.equal(sim.rooms()[LOUNGE]?.identity, 2);
      } else {
        assert.equal(reply, UNAVAILABLE);
        assert.deepEqual(sim.launches, [TEMPORARY]);
        assert.equal(await sim.play(THIRD, RESTRICTED, THREE), 204);
      }
    });
  }
});

test("after a pool reduction a room can play immediately when its retired player's lease expires", async (t) => {
  const sim = musicRooms(t, server({ [MEMBER]: LOUNGE, [OTHER]: TEMPORARY }), SAMPLES);
  assert.equal(await sim.play(MEMBER, LOUNGE, ONE), 204);
  assert.equal(await sim.play(OTHER, TEMPORARY, TWO), 204);
  await sim.bots.get(1)!.exit(0);
  const { env } = sim.music as unknown as { env: MusicEnv };
  env.MUSIC_POOL_SIZE = "1";
  delete env.MUSIC_BOT_TOKEN_2;
  sim.time.now += LEASE_MS;

  assert.equal(await sim.play(OTHER, TEMPORARY, THREE), 204);
  assert.equal(sim.rooms()[TEMPORARY]?.identity, 1);
  assert.deepEqual(sim.hears(OTHER), [THREE]);
});

test("a start takes the player that cleanup frees during its permission check", async (t) => {
  const sim = musicRooms(t, server({ [MEMBER]: LOUNGE, [OTHER]: TEMPORARY }), SAMPLES, 1);
  assert.equal(await sim.play(MEMBER, LOUNGE, ONE), 204);
  sim.time.now += LEASE_MS;
  const fixture = globalThis.fetch;
  sim.hooks.reading = async () => {
    globalThis.fetch = (async (input: string | URL, init?: RequestInit) => {
      globalThis.fetch = fixture;
      await sim.music.alarm();
      return fixture(input, init);
    }) as typeof fetch;
  };
  assert.equal(await sim.play(OTHER, TEMPORARY, TWO), 204);
  assert.deepEqual([sim.leases(), sim.rooms()[TEMPORARY]!.queue], [[TEMPORARY], [TWO]]);
});

test("a start that expires or loses access while the old player stops takes no lease", async (t) => {
  for (const reason of ["deadline", "permission"]) await t.test(reason, async (t) => {
    const discord = server({ [MEMBER]: LOUNGE, [OTHER]: TEMPORARY });
    const sim = musicRooms(t, discord, SAMPLES, 1);
    assert.equal(await sim.play(OTHER, TEMPORARY, ONE), 204);
    sim.time.now += LEASE_MS;
    const { bot } = sim.bots.get(1)!;
    const stop = bot.stopAndConfirm.bind(bot);
    bot.stopAndConfirm = async (epoch) => {
      const confirmed = await stop(epoch);
      if (reason === "deadline") sim.time.now += 46_000;
      else denied(discord);
      return confirmed;
    };
    assert.equal(await sim.play(MEMBER, LOUNGE, TWO), reason === "deadline" ? 408 : 403);
    assert.deepEqual(sim.leases(), []);
    assert.deepEqual(sim.launches, [TEMPORARY]);
  });
});

for (const fault of [403, 503]) {
  test(`a start refused with ${fault} once its player is up frees the player for another room`, async (t) => {
    const discord = server({ [MEMBER]: LOUNGE, [OTHER]: TEMPORARY });
    const sim = musicRooms(t, discord, SAMPLES, 1);
    sim.hooks.starting = () => {
      if (fault === 403) discord.overwrites![LOUNGE] = [deny(MEMBER, 1, 1n << 20n)];
      else discord.down = true;
    };
    assert.equal(await sim.play(MEMBER, LOUNGE, ONE), fault);
    sim.hooks.starting = undefined;
    discord.down = false;
    await sim.settle();
    assert.deepEqual([sim.launches, sim.leases(), sim.rooms()], [[LOUNGE], [], {}]);
    assert.equal(await sim.play(OTHER, TEMPORARY, TWO), 204);
    assert.deepEqual(sim.hears(OTHER), [TWO]);
  });
}

for (const action of ["pause", "skip", "resume", "previous"]) {
  test(`a concurrent ${action} cannot keep the only player after a refused start`, async (t) => {
    const discord = server({ [MEMBER]: LOUNGE, [OTHER]: LOUNGE });
    const sim = musicRooms(t, discord, SAMPLES, 1);
    const fixture = globalThis.fetch;
    let control: unknown;
    sim.hooks.starting = () => {
      globalThis.fetch = (async (input: string | URL, init?: RequestInit) => {
        globalThis.fetch = fixture;
        control = await sim.command(OTHER, LOUNGE, action);
        denied(discord);
        return fixture(input, init);
      }) as typeof fetch;
    };
    assert.equal(await sim.play(MEMBER, LOUNGE, ONE), 403);
    assert.equal(control, 204);
    sim.hooks.starting = undefined;
    await sim.settle();
    assert.deepEqual(sim.leases(), []);
    discord.voice[OTHER] = TEMPORARY;
    assert.equal(await sim.play(OTHER, TEMPORARY, TWO), 204);
  });
}

test("a refused start leaves the player to another member starting in the same room, whichever answers first", async (t) => {
  for (const order of [[MEMBER, OTHER], [OTHER, MEMBER]] as const) await t.test(order[0] === MEMBER ? "refused first" : "refused last", async (t) => {
    const discord = server({ [MEMBER]: LOUNGE, [OTHER]: LOUNGE });
    const sim = musicRooms(t, discord, SAMPLES, 1);
    const { bot } = sim.bots.get(1)!, slow = order[1], fixture = globalThis.fetch;
    const enqueue = bot.enqueue.bind(bot), up = bot.startAndWaitForPorts.bind(bot);
    const first = Promise.withResolvers<void>();
    let arrived = 0, both!: () => void;
    const waiting = new Promise<void>((resolve) => { both = resolve; });
    bot.enqueue = (...args) => {
      const answer = enqueue(...args);
      if (++arrived === 2) both();
      return answer;
    };
    // The player comes up once both members wait for it, and MEMBER loses access by then.
    bot.startAndWaitForPorts = (async (options: Parameters<typeof up>[0]) => {
      await waiting;
      await up(options);
      discord.overwrites![LOUNGE] = [deny(MEMBER, 1, 1n << 20n)];
    }) as typeof up;
    t.mock.method(globalThis, "fetch", async (input: string | URL, init?: RequestInit) => {
      const answer = await fixture(input, init);
      if (sim.launches.length && String(input).includes(slow)) await first.promise;
      return answer;
    });
    const answers = await Promise.all(order.map((member) => sim.play(member, LOUNGE, member === MEMBER ? ONE : TWO).finally(() => first.resolve())));
    await sim.settle();
    assert.deepEqual(answers, order.map((member) => member === MEMBER ? 403 : 204));
    assert.deepEqual([sim.launches, sim.leases(), sim.rooms()[LOUNGE]?.queue], [[LOUNGE], [LOUNGE], [TWO]]);
  });
});

test("a start that arrives while a refused start's player shuts down gets a new player", async (t) => {
  for (const stops of [true, false]) await t.test(stops ? "the player stops" : "the player does not stop", async (t) => {
    const discord = server({ [MEMBER]: LOUNGE, [OTHER]: LOUNGE });
    const sim = musicRooms(t, discord, SAMPLES, 1);
    const { bot } = sim.bots.get(1)!, destroy = bot.destroy.bind(bot);
    let stop!: () => void;
    const stopping = new Promise<void>((resolve) => { stop = resolve; });
    bot.destroy = async () => {
      await stopping;
      if (stops) await destroy();
    };
    sim.hooks.starting = () => { discord.overwrites![LOUNGE] = [deny(MEMBER, 1, 1n << 20n)]; };
    assert.equal(await sim.play(MEMBER, LOUNGE, ONE), 403);
    const entered = Promise.withResolvers<void>();
    const enqueue = bot.enqueue.bind(bot);
    bot.enqueue = (...args) => {
      const result = enqueue(...args);
      entered.resolve();
      return result;
    };
    let answered = false;
    const other = sim.play(OTHER, LOUNGE, TWO).finally(() => { answered = true; });
    await entered.promise;
    assert.deepEqual([answered, sim.leases()], [false, [LOUNGE]], "the room keeps its player until it has stopped");
    stop();
    assert.equal(await other, stops ? 204 : 409);
    assert.deepEqual([sim.launches, sim.leases(), sim.rooms()[LOUNGE]], stops
      ? [[LOUNGE, LOUNGE], [LOUNGE], { identity: 1, epoch: 2, queue: [TWO], paused: false }]
      : [[LOUNGE], [LOUNGE], { identity: 1, epoch: 1, queue: [], paused: false }]);
  });
});

test("a refused start leaves a player that already has a song alone", async (t) => {
  const discord = server({ [MEMBER]: LOUNGE });
  const sim = musicRooms(t, discord, SAMPLES, 1);
  assert.equal(await sim.play(MEMBER, LOUNGE, ONE), 204);
  denied(discord);
  assert.equal(await sim.play(MEMBER, LOUNGE, TWO), 403);
  await sim.settle();
  assert.deepEqual([sim.leases(), sim.rooms()[LOUNGE]?.queue], [[LOUNGE], [ONE]]);
});

test("losing Connect during lookup leaves the only player free for another room", async (t) => {
  const discord = server({ [MEMBER]: LOUNGE, [OTHER]: TEMPORARY });
  const sim = musicRooms(t, discord, SAMPLES, 1);
  sim.hooks.reading = async () => { discord.overwrites![LOUNGE] = [deny(MEMBER, 1, 1n << 20n)]; };
  assert.equal(await sim.play(MEMBER, LOUNGE, ONE), 403);
  assert.equal(await sim.play(OTHER, TEMPORARY, TWO), 204);
  assert.deepEqual(sim.launches, [TEMPORARY]);
  assert.deepEqual(sim.hears(OTHER), [TWO]);
});

test("a player selected during lookup must be able to check the room before taking a slot", async (t) => {
  for (const blocked of [1, 2]) {
    await t.test(`player 1 becomes ${blocked === 1 ? "free" : "busy"}`, async (t) => {
      const discord = server({ [MEMBER]: LOUNGE, [OTHER]: TEMPORARY, [THIRD]: RESTRICTED });
      discord.roles = { [THIRD]: [REGULAR] };
      const sim = musicRooms(t, discord, SAMPLES);
      hideLounge(blocked);
      if (blocked === 1) assert.equal(await sim.play(OTHER, TEMPORARY, TWO), 204);
      sim.hooks.reading = async () => {
        sim.hooks.reading = undefined;
        if (blocked === 1) await sim.bots.get(1)!.exit(0);
        else assert.equal(await sim.play(OTHER, TEMPORARY, TWO), 204);
      };
      assert.equal(await sim.play(MEMBER, LOUNGE, ONE), 503);
      assert.deepEqual(sim.launches, [TEMPORARY]);
      assert.equal(await sim.play(THIRD, RESTRICTED, THREE), 204);
    });
  }
});

test("a missing track, a disconnect and an old command stay in their own room", async (t) => {
  const discord = server({ [MEMBER]: LOUNGE, [OTHER]: TEMPORARY, [THIRD]: RESTRICTED });
  discord.roles = { [THIRD]: [REGULAR] };
  const sim = musicRooms(t, discord, SAMPLES);
  await sim.play(MEMBER, LOUNGE, ONE);
  await sim.play(OTHER, TEMPORARY, TWO);
  const before = sim.rooms();
  assert.equal(await sim.play(MEMBER, LOUNGE, MISSING), 422);
  assert.deepEqual(sim.rooms(), before);

  const old = { guild: GUILD, channel: LOUNGE, identity: 1, epoch: 1 };
  await sim.bots.get(1)!.exit(137);
  assert.deepEqual([sim.rooms(), sim.leases()], [{ [TEMPORARY]: before[TEMPORARY] }, [TEMPORARY]]);
  assert.equal(await sim.command(MEMBER, LOUNGE, "skip"), 404);

  for (const [member, room, epoch] of [[THIRD, RESTRICTED, 2], [MEMBER, LOUNGE, 3]] as const) {
    assert.equal(await sim.play(member, room, THREE), 204);
    const reused = sim.rooms();
    assert.deepEqual(reused[room], { identity: 1, epoch, queue: [THREE], paused: false });
    const { bot } = sim.bots.get(1)!, expires = sim.time.now + 5_000;
    for (const action of ["pause", "skip", "stop"] as const) {
      assert.equal((await bot.command(old, MEMBER, { action }, expires)).status, 409, `${action} from the ended session`);
    }
    assert.equal(await bot.enqueue(old, MEMBER, ONE, 1000, expires), 409);
    if (room !== LOUNGE) assert.equal(await sim.command(MEMBER, LOUNGE, "skip"), 404, "the old room no longer has a player");
    assert.deepEqual(sim.rooms(), reused);
    assert.deepEqual(reused[TEMPORARY], before[TEMPORARY]);
    assert.equal(await sim.command(member, room, "stop"), 204);
  }
});

const denied = (discord: Discord) => { discord.overwrites![LOUNGE] = [deny(MEMBER, 1, 1n << 31n)]; };
const down = (discord: Discord) => { discord.down = true; };

test("a start whose room's player ends during the track lookup takes no replacement player unless it may start", async (t) => {
  for (const [name, change, refusal] of [["denied", denied, 403], ["Discord down", down, 503]] as const) {
    await t.test(name, async (t) => {
      const discord = server({ [MEMBER]: LOUNGE, [OTHER]: LOUNGE, [THIRD]: TEMPORARY });
      const sim = musicRooms(t, discord, SAMPLES, 1);
      assert.equal(await sim.play(OTHER, LOUNGE, ONE), 204);
      change(discord);
      sim.hooks.reading = async () => {
        sim.hooks.reading = undefined;
        await sim.bots.get(1)!.exit(0);
      };
      assert.equal(await sim.play(MEMBER, LOUNGE, TWO), refusal);
      assert.deepEqual([sim.launches, sim.leases()], [[LOUNGE], []], "the refused start launched no replacement");
      discord.down = false;
      assert.equal(await sim.play(THIRD, TEMPORARY, THREE), 204, "the player is still free for a permitted room");
    });
  }
});

test("resume, previous and the card's play start audio only for a member who may use music there; pause and skip stay open", async (t) => {
  for (const [name, change, status, reply] of [["denied", denied, 403, notPermitted(LOUNGE)], ["Discord down", down, 503, UNAVAILABLE]] as const) {
    await t.test(name, async (t) => {
      const discord = server({ [MEMBER]: LOUNGE, [OTHER]: LOUNGE });
      const sim = musicRooms(t, discord, SAMPLES);
      assert.equal(await sim.play(OTHER, LOUNGE, ONE), 204);
      change(discord);
      assert.equal(await sim.command(MEMBER, LOUNGE, "pause"), 204);
      assert.equal(await sim.command(MEMBER, LOUNGE, "resume"), status);
      assert.equal(await sim.press(MEMBER, LOUNGE, "play"), reply);
      assert.deepEqual(sim.hears(MEMBER), [], "still paused");
      assert.equal(await sim.command(MEMBER, LOUNGE, "skip"), 204);
      assert.equal(await sim.command(MEMBER, LOUNGE, "previous"), status);
      assert.equal(await sim.press(MEMBER, LOUNGE, "previous"), reply);
      assert.deepEqual([sim.hears(MEMBER), sim.commands(LOUNGE)], [[], ["enqueue", "pause", "skip"]], "still silent");
    });
  }
});

// One read is slow and the member moves away or loses permission while it waits. The slow read answers after the change, or
// before it with the answer delayed on the way. Each change lands before a later read the bot makes before it starts audio.
// A change after the bot's last answers is a Discord limit, not tested: Discord can't check and start in one step.
test("a start is denied when the member moves away or loses permission during any read it waits on", async (t) => {
  type Read = "voice" | "permission" | "session";
  const moved = (discord: Discord) => { discord.voice[MEMBER] = TEMPORARY; };
  const rows: { name: string; via: "play" | "press"; slow: Read; nth: number; change?: (discord: Discord) => void;
    answer?: "after" | "before"; fault?: number; deadline?: true; expect: number | string }[] = [];
  for (const [what, change, press] of [["moves away", moved, notListening(LOUNGE)], ["loses permission", denied, notPermitted(LOUNGE)]] as const) {
    for (const answer of ["after", "before"] as const) {
      for (const slow of ["voice", "permission", "session"] as const) {
        rows.push({ name: `${what} during a slow ${slow} read answered ${answer} it`, via: "play", slow, nth: 1, change, answer, expect: 403 });
      }
      for (const slow of ["voice", "permission"] as const) {
        rows.push({ name: `card play, ${what} during a slow ${slow} read answered ${answer} it`, via: "press", slow, nth: 1, change, answer,
          expect: press });
      }
    }
    rows.push({ name: `card play, ${what} during the player's session read`, via: "press", slow: "session", nth: 1, change, expect: press });
  }
  rows.push(
    { name: "moves away during the last voice read", via: "play", slow: "voice", nth: 2, change: moved, answer: "after", expect: 403 },
    { name: "loses permission during the last permission read", via: "play", slow: "permission", nth: 2, change: denied, answer: "after", expect: 403 },
    { name: "the deadline passes during the session read", via: "play", slow: "session", nth: 1, deadline: true, expect: 408 },
    { name: "the last voice read fails", via: "play", slow: "voice", nth: 2, fault: 500, expect: 503 },
    { name: "the last voice read finds no voice state", via: "play", slow: "voice", nth: 2, fault: 404, expect: 403 },
    { name: "the last permission read fails", via: "play", slow: "permission", nth: 2, fault: 500, expect: 503 },
  );
  for (const row of rows) {
    await t.test(row.name, async (t) => {
      const discord = server({ [MEMBER]: LOUNGE, [OTHER]: LOUNGE, [THIRD]: TEMPORARY });
      const sim = musicRooms(t, discord, SAMPLES, 2);
      assert.equal(await sim.play(OTHER, LOUNGE, ONE), 204);
      assert.equal(await sim.play(THIRD, TEMPORARY, THREE), 204);
      if (row.via === "press") assert.equal(await sim.command(OTHER, LOUNGE, "pause"), 204);
      const before = structuredClone({ rooms: sim.rooms(), launches: sim.launches, leases: sim.leases(), a: sim.commands(LOUNGE),
        b: sim.commands(TEMPORARY) });
      let landed = false;
      const land = () => {
        assert.deepEqual(sim.commands(LOUNGE), before.a, "the change lands before the start reaches the player");
        row.change?.(discord);
        if (row.deadline) sim.time.now += 60_000;
        landed = true;
      };
      const turn = () => new Promise<void>((resolve) => setImmediate(resolve));
      const seen = { voice: 0, permission: 0, session: 0 };
      const fixture = globalThis.fetch;
      globalThis.fetch = (async (input: string | URL, init?: RequestInit) => {
        const path = new URL(String(input)).pathname;
        const read = path.endsWith(`/voice-states/${MEMBER}`) ? "voice" : path.endsWith(`/channels/${LOUNGE}`) ? "permission" : undefined;
        if (!read || ++seen[read] !== row.nth || read !== row.slow) return fixture(input, init);
        if (row.fault) {
          landed = true;
          return new Response(null, { status: row.fault });
        }
        const early = row.answer === "before" ? await fixture(input, init) : undefined;
        await turn();
        land();
        await turn();
        return early ?? fixture(input, init);
      }) as typeof fetch;
      if (row.slow === "session") {
        const storage = sim.bots.get(1)!.bot.ctx.storage as unknown as { get: (key: string) => Promise<unknown> };
        const get = storage.get;
        storage.get = async (key: string) => {
          const value = await get(key);
          if (!landed && seen.permission >= 1) {
            await turn();
            land();
          }
          return value;
        };
      }
      const got = row.via === "play" ? await sim.play(MEMBER, LOUNGE, TWO) : await sim.press(MEMBER, LOUNGE, "play");
      assert.ok(landed, "the slow read happened");
      assert.equal(got, row.expect);
      assert.deepEqual([sim.rooms(), sim.launches, sim.leases(), sim.commands(LOUNGE), sim.commands(TEMPORARY)],
        [before.rooms, before.launches, before.leases, before.a, before.b], "no track, start, player or other room changed");
    });
  }
});
