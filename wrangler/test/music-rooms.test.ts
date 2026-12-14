import assert from "node:assert/strict";
import { test } from "node:test";
import { allow, deny, type Discord } from "./fixtures/music-discord.ts";
import { musicRooms } from "./fixtures/music-rooms.ts";
import { notPermitted, UNAVAILABLE } from "../src/music/guild.ts";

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
      assert.deepEqual([sim.launches, sim.rooms()[LOUNGE]!.queue], [[LOUNGE], []], "denied after the wait, before the queue");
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

test("permission revoked while the player reads the member's voice state refuses the enqueue", async (t) => {
  const discord = server({ [MEMBER]: LOUNGE, [OTHER]: LOUNGE });
  const sim = musicRooms(t, discord, SAMPLES);
  assert.equal(await sim.play(OTHER, LOUNGE, ONE), 204);
  sim.hooks.discord = (path) => { if (path.endsWith(`/voice-states/${MEMBER}`)) denied(discord); };
  assert.equal(await sim.play(MEMBER, LOUNGE, TWO), 403);
  assert.deepEqual(sim.rooms()[LOUNGE]!.queue, [ONE]);
});
