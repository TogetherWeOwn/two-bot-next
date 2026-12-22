// Runs the B3 cases against the probe (b3-probe.ts) and puts the fixture room back as it found it.
// Receipts carry case names, statuses and outcomes only, never a room, member or guild ID.
import { randomBytes } from "node:crypto";
import { readFile, rename, rm, writeFile } from "node:fs/promises";
import { setTimeout as sleep } from "node:timers/promises";

const VIEW = 1n << 10n, CONNECT = 1n << 20n, APP_COMMANDS = 1n << 31n;
export const STAGING_NAME = "TWO Staging";
const VOICE = [2, 13];

/**
 * Each case: the member who calls (`present` sits in the fixture room, `absent` is in no voice channel), the room the call
 * names, an overwrite the run adds for the present member, and the outcome each revision must give:
 * allowed, refused, absent (see `outcome`), busy, or none (no session). A `late` case changes Discord while its play waits
 * at the probe's hold instead: `late` is the bit it denies, or "move" to move the member to the other room (see `lateOutcome`).
 */
const actions = (name, deny, baseline, candidate) => ["play", "resume", "previous"].map((action) =>
  ({ name: `${name}: ${action}`, member: "present", room: "room", deny, action, expect: { baseline, candidate } }));
export const CASES = [
  ...actions("present, permitted", 0n, "allowed", "allowed"),
  ...actions("present, Use Application Commands denied", APP_COMMANDS, "allowed", "refused"),
  ...actions("present, Connect denied", CONNECT, "allowed", "refused"),
  // The baseline checks no permission, so its start after the confirmed denial is the stale start #3423 refuses.
  { name: "present, Connect denied while the play waits", member: "present", room: "room", deny: 0n, late: CONNECT, action: "play",
    expect: { baseline: "stale start", candidate: "refused" } },
  // Last of the overwrites: Discord may drop a member from a room they can no longer see, which fails the presence check.
  ...actions("present, View Channel denied", VIEW, "allowed", "refused"),
  { name: "present elsewhere: play in the other room", member: "present", room: "other", deny: 0n, action: "play",
    expect: { baseline: "busy", candidate: "absent" } },
  { name: "in no voice channel: play", member: "absent", room: "room", deny: 0n, action: "play", expect: { baseline: "absent", candidate: "absent" } },
  { name: "in no voice channel: resume", member: "absent", room: "room", deny: 0n, action: "resume", expect: { baseline: "absent", candidate: "absent" } },
  { name: "present, permitted: stop", member: "present", room: "room", deny: 0n, action: "stop", expect: { baseline: "allowed", candidate: "allowed" } },
  { name: "after stop: resume", member: "present", room: "room", deny: 0n, action: "resume", expect: { baseline: "none", candidate: "none" } },
];

/**
 * The move cases, run apart (`b3-run.mjs move`) because they need a present member who stays connected through a server
 * move, which the workflow's listener does not: it leaves when its voice channel changes.
 */
export const MOVE_CASES = [
  CASES[0],
  { name: "present, moved to the other room while the play waits", member: "present", room: "room", deny: 0n, late: "move", action: "play",
    expect: { baseline: "absent", candidate: "absent" } },
  CASES.find(({ name }) => name === "present, permitted: stop"),
];

/** A failure the runner described itself. Its message names no ID and quotes no answer, so a receipt may carry it. */
class Fault extends Error {}
/** Discord's own answer that it did not make a change, so the change is not still on its way. */
class Refused extends Fault {}
/** What a receipt says for any other failure: a parse error, a network error or a test double may quote IDs or bodies. */
const FAILED = "the call failed";

/** The actions each revision must check permissions for before it starts music: #3423 reads the room, guild and member. */
const CHECKED = { baseline: [], candidate: ["play", "resume", "previous"] };
const PERMISSION_READS = ["channel", "guild", "member"];
const ABOUT = { channel: "room", guild: "fixture", member: "caller" };
const BIT_NAMES = { view_channel: 1n << 10n, connect: 1n << 20n, use_application_commands: 1n << 31n };
/** The status each voice placement needs: Discord places a member only in a 200 and finds none in a 404. */
const SAW_STATUS = { target: 200, elsewhere: 200, none: 404 };
const isStatus = (value) => Number.isInteger(value) && value >= 100 && value <= 599;
const isRead = (read) => isStatus(read?.status) && (read.read !== "voice" || read.saw === "unknown" || SAW_STATUS[read.saw] === read.status);

/**
 * Whether an answer's fields can carry a verdict: an HTTP status, a list of received commands, reads with HTTP statuses
 * and voice placements their status supports, and null or permissions with a list of missing bits and an overwrite that
 * is null or exact bits (a refusal needs bits). Fields the verdicts compare exactly are left to `outcome`. A receipt copies the status only from an
 * answer that passes, so a malformed one never reaches the workflow summary.
 */
export function wellFormed({ status, received, reads, permissions }) {
  return isStatus(status) && Array.isArray(received) && Array.isArray(reads) && reads.every(isRead)
    && (permissions === null || Array.isArray(permissions?.missing)
      && (permissions.overwrite === null || isBits(permissions.overwrite)));
}

/**
 * What a probe answer proves happened, from the evidence the probe returns rather than from the status alone.
 * allowed: the player received the command exactly once, and nothing else, after reading the caller in the room as the
 *   player identity.
 * refused: no command was received, and the player identity read the caller in the room, then the room, the guild and the
 *   caller's member object, each successfully, and those answers leave exactly the case's denied bits missing with the
 *   run's overwrite in place. A failed, missing or mismatched read proves nothing: musicRefusal answers 403 for those too.
 * absent: no command was received, the player identity read the caller elsewhere or in no voice channel, and read no permission.
 * On a revision that checks permissions before starting (CHECKED), allowed also needs those reads and no missing bit.
 * Permissions recomputed without those reads, or any malformed field (see `wellFormed`), prove nothing: unproven.
 */
export function outcome(answer, deny = 0n, revision = "candidate") {
  if (!wellFormed(answer)) return "unproven";
  const { action, status, kind, received, reads, permissions } = answer;
  const at = reads.map((read) => read.read).lastIndexOf("voice");
  const voice = reads[at];
  const after = at < 0 ? [] : reads.slice(at + 1).filter((read) => PERMISSION_READS.includes(read.read));
  const byPlayer = voice?.as === "player" && voice.about === "caller";
  const sent = action === "play" ? "enqueue" : action;
  const checked = PERMISSION_READS.every((name) =>
    after.some((read) => read.read === name && read.status === 200 && read.as === "player" && read.about === ABOUT[name]));
  const failed = after.some((read) => read.status !== 200 || read.as !== "player" || read.about !== ABOUT[read.read]);
  if (permissions !== null && !checked) return "unproven";
  if (status === 204 && received.length === 1 && received[0] === sent && byPlayer && voice.saw === "target"
    && (checked && !failed && permissions?.missing.length === 0 || after.length === 0 && !CHECKED[revision].includes(action))) return "allowed";
  if (status === 403 && received.length === 0 && byPlayer && voice.saw === "target" && checked && !failed && permissions && deny) {
    const expected = Object.entries(BIT_NAMES).filter(([, bit]) => deny & bit).map(([name]) => name);
    const applied = permissions.overwrite !== null && (BigInt(permissions.overwrite.deny) & deny) === deny;
    // Element by element: join() would read a nested list as the names it holds.
    if (applied && permissions.missing.length === expected.length && expected.every((name, at) => permissions.missing[at] === name)) return "refused";
  }
  if (status === 403 && received.length === 0 && byPlayer && (voice.saw === "elsewhere" || voice.saw === "none") && after.length === 0) return "absent";
  if (status === 200 && kind === "pool_busy" && received.length === 0) return "busy";
  if (status === 404 && received.length === 0) return "none";
  return "unproven";
}

/** Whether the probe's answer echoes exactly the call `sent`, so it is for that call and no other. */
const echoes = (answer, sent) => {
  const echoed = answer?.request;
  return Boolean(echoed) && Object.keys(echoed).length === Object.keys(sent).length && Object.entries(sent).every(([key, value]) => echoed[key] === value);
};
const isCount = (value) => Number.isSafeInteger(value) && value >= 0;
/** Each pool player once, in identity order, with the commands it received and its queue's length. */
const isPlayers = (players) => Array.isArray(players) && players.length > 0 && players.every((player, at) => player?.identity === at + 1
  && Array.isArray(player.received) && player.received.every((action) => typeof action === "string") && isCount(player.queued));
const queues = (players) => players.map(({ queued }) => queued).join();

/**
 * Who holds each of `channels` and each player's queue, read from the probe without controlling anything: `rooms` names,
 * per channel, the identity of the player bound to it or null. Throws unless the answer is for this read and whole.
 */
async function holders(sessions, channels) {
  const nonce = randomBytes(16).toString("hex");
  const answer = await sessions(channels, nonce);
  const echoed = answer?.request;
  const players = answer?.players;
  if (!echoed || Object.keys(echoed).length !== 3 || echoed.action !== "rooms" || echoed.nonce !== nonce
    || !Array.isArray(echoed.channels) || echoed.channels.length !== channels.length || !channels.every((channel, at) => echoed.channels[at] === channel)
    || !Array.isArray(players) || players.length === 0 || !players.every((player, at) => player?.identity === at + 1 && isCount(player.queued))
    || !Array.isArray(answer.rooms) || answer.rooms.length !== channels.length
    || !answer.rooms.every((identity) => identity === null || Number.isInteger(identity) && identity >= 1 && identity <= players.length)) {
    throw new Fault("the probe's room read is malformed");
  }
  return { rooms: answer.rooms, queued: players.map(({ queued }) => queued) };
}
/**
 * Why the run must not start: a fixture room has a session or a player holds a queue, so something there is someone
 * else's, or the read failed. Null when every room is unbound and every queue empty.
 */
const busy = async (sessions, channels) => {
  try {
    const { rooms, queued } = await holders(sessions, channels);
    return rooms.every((identity) => identity === null) && queued.every((count) => count === 0) ? null : BUSY;
  } catch (failure) {
    return failure instanceof Fault ? failure.message : FAILED;
  }
};
const BUSY = "a fixture room already has a session or a player holds a queue, so the run touched nothing";
const notOurs = (slot, done) => `room ${slot + 1}'s player is not the one the run started, so ${done}`;
const UNTRUSTED = "the room's play has no answer the run can trust, so the room was left as it is";
/** Whether a stop's answer shows `identity`, the room's recorded player, took exactly that stop and emptied its queue. */
const stopped = (answer, identity, revision) => {
  const takers = isPlayers(answer.players) ? answer.players.filter(({ received }) => received.length) : [];
  return outcome({ ...answer, action: "stop" }, 0n, revision) === "allowed" && takers.length === 1 && takers[0].identity === identity
    && takers[0].received.join() === "stop" && takers[0].queued === 0;
};

/**
 * Releases the run's own player `identity` from `channels[slot]`. A room read as unbound with that player's queue empty
 * is already released. A room still bound to that player is stopped by `stop`, which counts only from that player's
 * answer and a read showing the room released after it. A room bound to anyone else is left as it is, and so is one whose
 * stop cannot be sent safely: `stop` throws a Fault saying why.
 */
async function release({ sessions, channels, slot, identity, stop, revision }) {
  const free = ({ rooms, queued }) => rooms[slot] === null && queued[identity - 1] === 0;
  try {
    const found = await holders(sessions, channels);
    if (free(found)) return { restored: true };
    if (found.rooms[slot] !== identity) return { restored: false, error: notOurs(slot, "the room was left as it is") };
    if (stopped(await stop(), identity, revision) && free(await holders(sessions, channels))) return { restored: true };
  } catch (failure) {
    if (failure instanceof Fault) return { restored: false, error: failure.message };
  }
  return { restored: false, error: "the stop was not confirmed" };
}
/** Throws unless `member` is in `room`, so a final stop is sent only by a member Discord places there. */
async function seated(discord, member, room) {
  const where = await presence(discord, member, room);
  if (where !== "room") throw new Fault(`presence was ${where}, so the room's session was left as it is`);
}

/**
 * What a call held at the probe while the run changed Discord proves. The change counts only when the call was held at
 * its lookup, which comes before every revision's last Discord reads; the run saw the change in Discord before releasing
 * it; the hold ended by that release; and the change was still in place after the answer. Anything less is unverified,
 * whatever the answer says, and so is a 422: the play's lookup ran out under the hold, so its answer says nothing about the
 * change. After a counted change any command the player received is a stale start. A refusal counts
 * only as `outcome` proves it, so from reads that show the change, with no player's queue changed since `before`.
 */
export function lateOutcome(answer, { held, confirmed, kept, before }, deny = 0n, revision = "candidate") {
  if (!held || !confirmed || !kept || answer.hold !== "released" || answer.status === 422) return "unverified";
  if (!wellFormed(answer)) return "unproven";
  if (answer.received.length) return "stale start";
  const result = outcome(answer, deny, revision);
  return (result === "refused" || result === "absent") && isPlayers(answer.players) && before !== undefined
    && queues(answer.players) === before ? result : "unproven";
}

/** Where `member` is relative to `room`: in it, in no voice channel, elsewhere, or unknown when Discord did not say. */
async function presence(discord, member, room) {
  try {
    const channel = await discord.voice(member);
    return channel === room ? "room" : channel === null ? "none" : typeof channel === "string" ? "elsewhere" : "unknown";
  } catch {
    return "unknown";
  }
}

/** A Discord snowflake: 17 to 20 digits without a leading zero, below 2^64. */
const snowflake = (value) => typeof value === "string" && /^[1-9][0-9]{16,19}$/.test(value) && BigInt(value) < 1n << 64n;
const BITS = /^[0-9]+$/;
const isBitString = (value) => typeof value === "string" && BITS.test(value);
/** An overwrite's allow and deny, exactly: two permission strings and nothing else. */
const isBits = (value) => value !== null && typeof value === "object" && Object.keys(value).sort().join() === "allow,deny"
  && isBitString(value.allow) && isBitString(value.deny);

/**
 * Discord's answer for channel `id`, if it is that voice room of `guild` with a whole overwrite list: each entry a role
 * or member ID with exact bits, one per target. Otherwise throws, so a malformed entry never reads as "no overwrite".
 */
function voiceRoom(channel, guild, id) {
  const list = channel?.permission_overwrites;
  if (channel?.id !== id || channel.guild_id !== guild || !VOICE.includes(channel.type) || !Array.isArray(list)
    || !list.every((overwrite) => snowflake(overwrite?.id) && [0, 1].includes(overwrite.type)
      && isBitString(overwrite.allow) && isBitString(overwrite.deny))
    || new Set(list.map((overwrite) => `${overwrite.type}:${overwrite.id}`)).size !== list.length) {
    throw new Fault("the room's permission data is incomplete");
  }
  return list;
}

/**
 * The member's overwrite in the fixture room as Discord returned it, or null when they have none. Throws unless the answer
 * is that room, so missing permission data never reads as "no overwrite".
 */
function overwriteIn(channel, { guild, room }, member) {
  const own = voiceRoom(channel, guild, room).find((overwrite) => overwrite.type === 1 && overwrite.id === member);
  return own ? { allow: own.allow, deny: own.deny } : null;
}
const same = (a, b) => a === b || (a !== null && b !== null && a.allow === b.allow && a.deny === b.deny);
/** Whether an overwrite denies any bit the cases deny, as one that a run left behind does. */
const denies = (overwrite) => overwrite !== null && (BigInt(overwrite.deny) & (VIEW | CONNECT | APP_COMMANDS)) !== 0n;

const BY_HAND = "follow docs/staging-music-b3-probe.md";
/** Why a restore wrote nothing, or what it could not confirm: fixed sentences, so a receipt may carry them. */
const KEPT = {
  journal: "the journal is not a snapshot of the fixture room's listener",
  changed: "the listener's overwrite was changed outside the run, so it was left as it is",
  unread: "the journal or the room could not be read",
  differs: "the room did not read back as the snapshot after the write",
  moved: "the listener was moved outside the run, so they were left where they are",
  denied: `the listener is already denied what the cases deny, perhaps by a run that was never cleaned up, so nothing was changed: ${BY_HAND}`,
  unknown: "the listener is unknown, so the room could not be checked",
  late: `Discord never answered the run's last change, so it may still arrive: ${BY_HAND}`,
};

// A change Discord never answered may still arrive this long after it was sent. Later than that, the network has dropped it.
const ARRIVES_MS = 5 * 60_000;
// How long a restore watches for such a change, inside the time the workflow gives cleanup.
const SETTLE_MS = 15_000, POLL_MS = 1_000;

/**
 * Makes one change that `restore` can undo. The journal says when it was `sent` until Discord has answered, so after a run
 * killed in between `restore` knows that the change may still arrive.
 */
async function journaled(journal, state, send) {
  await journal.write({ ...state, sent: Date.now() });
  try {
    await send();
  } catch (failure) {
    if (failure instanceof Refused) await journal.write(state);
    throw failure;
  }
  await journal.write(state);
}

/**
 * Undoes the run's own change to the listener's overwrite on the fixture room, and only that. The journal holds the
 * fixture room, the listener, the overwrite the run found (`original`) and the one it last wrote or is about to write
 * (`applied`, null when nothing of the run's is in place). The room is read first: if it holds `original` nothing is
 * written; if it holds `applied` the original is written back and read back. Any other value is someone else's change:
 * nothing is written and the journal is kept. The journal is also kept, without a write, when it cannot be read or is
 * not a whole snapshot of the room and listener the caller names (`fixture`, known apart from the journal), or when the
 * room's answer is not whole. A journal may also name the room the run moved the listener to (`moved`): a listener still
 * there is moved back to the fixture room and read back there, one already back is left alone, and one anywhere else
 * was moved by someone else and stays. A change Discord never answered (`sent`) may arrive after the process that sent it is
 * gone. A room that does not show it yet is watched for a while, and counts as restored only once the change has arrived and
 * been undone, or is too old to arrive. Without a journal nothing is written, and the room counts as restored only if the
 * listener is not denied what the cases deny, since such a denial may be a run's whose journal is lost. Answers { restored }
 * and, when not restored, a fixed `error`. Safe to run again, but only once every other process using the journal has ended.
 * Discord has no conditional write, so a change made between the read and the write is still overwritten.
 */
export async function restore({ discord, journal, fixture, wait = sleep }) {
  try {
    const now = async () => overwriteIn(await discord.channel(fixture.room), fixture, fixture.member);
    const saved = await journal.read();
    if (saved === null) {
      // A capacity run names no such room, and changes no setting.
      if (fixture.room === undefined) return { restored: true };
      if (!snowflake(fixture.member)) return { restored: false, error: KEPT.unknown };
      return denies(await now()) ? { restored: false, error: KEPT.denied } : { restored: true };
    }
    const { room, member, original, applied, moved = null, sent = null } = saved;
    if (!snowflake(fixture.room) || room !== fixture.room || !snowflake(fixture.member) || member !== fixture.member
      || !(original === null || isBits(original)) || !(applied === null || isBits(applied))
      || !(moved === null || snowflake(moved) && moved !== room) || !(sent === null || isCount(sent))) {
      return { restored: false, error: KEPT.journal };
    }
    if (sent !== null && Date.now() - sent < ARRIVES_MS) {
      // Only the change itself: someone else's, put back a moment later, would pass for it while it is still on its way.
      const arrived = async () => moved ? await discord.voice(member) === moved : same(await now(), applied);
      const until = Date.now() + SETTLE_MS;
      for (let polls = SETTLE_MS / POLL_MS; !await arrived(); polls--) {
        if (polls <= 0 || Date.now() >= until) return { restored: false, error: KEPT.late };
        await wait(POLL_MS);
      }
    }
    // A change seen in place is no longer on its way, so a restore that takes over from this one need not wait for it.
    const inPlace = async () => { if (sent !== null) await journal.write({ room, member, original, applied, moved }); };
    if (moved) {
      const where = await discord.voice(member);
      if (where !== room && where !== moved) return { restored: false, error: KEPT.moved };
      if (where === moved) {
        await inPlace();
        await discord.move(member, room);
        if (await discord.voice(member) !== room) return { restored: false, error: KEPT.differs };
      }
    }
    const current = await now();
    if (!same(current, original)) {
      if (applied === null || !same(current, applied)) return { restored: false, error: KEPT.changed };
      await inPlace();
      if (original) await discord.put(room, member, original);
      else await discord.remove(room, member);
      if (!same(await now(), original)) return { restored: false, error: KEPT.differs };
    }
    await journal.clear();
    return { restored: true };
  } catch {
    return { restored: false, error: KEPT.unread };
  }
}

/**
 * Checks the fixture is TWO Staging's, that the member is not already denied what the cases deny and that neither room has a
 * session nor any player a queue. Then it snapshots the member's overwrite, tells `note` what that was in case the journal is
 * lost, runs every case and restores after each. A play that starts a session is the run's only when its answer
 * names the one player that took it and the room then reads bound to that player; the run records it before any later
 * read can fail. Before each case both rooms must still be bound as recorded, an allowed step counts only from the
 * room's recorded player, and a stop only when that player took it and emptied its queue. After the final restore the
 * run releases each player it still holds (see `release`), and reports, apart from the room's settings, any room whose
 * play reached a player it cannot name: that session is left alone.
 */
export async function runCases({ revision, fixture, probe, control, sessions, discord, journal, cases = CASES, note = () => {}, wait = sleep }) {
  const { guild, room, other, member, absent } = fixture;
  const [server, target, second] = await Promise.all([discord.guild(guild), discord.channel(room), discord.channel(other)])
    .catch(() => []);
  let original;
  try {
    original = overwriteIn(target, fixture, member);
    voiceRoom(second, guild, other);
  } catch {
    original = undefined;
  }
  if (server?.id !== guild || server.name !== STAGING_NAME || room === other || member === absent || original === undefined) {
    return [{ case: "preflight", ok: false, error: "the fixture guild and rooms are not TWO Staging's voice rooms with whole permission data" }];
  }
  // A denial some earlier run left would be snapshotted as the room's own setting and kept for good.
  if (denies(original)) return [{ case: "preflight", ok: false, error: KEPT.denied }];
  const taken = await busy(sessions, [room, other]);
  if (taken) return [{ case: "preflight", ok: false, error: taken }];
  note(`b3: the listener's own overwrite before the run: ${original ? `allow ${original.allow}, deny ${original.deny}` : "none"}`);
  await journal.write({ room, member, original, applied: null });
  // After a case's restore the run has nothing of its own in place, so the journal says so instead of being cleared.
  const settled = { ...journal, clear: () => journal.write({ room, member, original, applied: null }) };
  const receipts = [];
  const channels = [room, other];
  // The player the run started in each room and has not confirmed stopped, and the rooms whose play reached a player
  // the run cannot name.
  const owned = [null, null];
  const unsure = new Set();
  // Each player's queue after the last answer: a late refusal must leave them all as they were.
  let queued;
  const denying = (bits) => ({ allow: String(BigInt(original?.allow ?? 0) & ~bits), deny: String(BigInt(original?.deny ?? 0) | bits) });
  try {
    for (const { name, member: caller, room: where, deny, late, action, expect } of cases) {
      const id = caller === "present" ? member : absent;
      const needs = caller === "present" ? "room" : "none";
      const receipt = { case: name, action, expected: expect[revision] };
      const slot = where === "room" ? 0 : 1;
      try {
        const bound = (await holders(sessions, channels)).rooms.findIndex((identity, at) => identity !== owned[at]);
        if (bound >= 0) throw new Fault(notOurs(bound, "the run sent nothing"));
        // The member's overwrite this case needs, read back from Discord before and after the call: a write Discord ignored,
        // applied to someone else or undone during the call fails the case whatever the probe answers.
        const wanted = deny ? denying(deny) : original;
        const inEffect = async (when, expected = wanted) => {
          if (!same(overwriteIn(await discord.channel(room), fixture, member), expected)) throw new Fault(`the case's overwrite was not in effect ${when} the call`);
        };
        if (deny) {
          // The run writes only over the overwrite it found, and journals the write before making it.
          if (!same(overwriteIn(await discord.channel(room), fixture, member), original)) throw new Fault(KEPT.changed);
          await journaled(journal, { room, member, original, applied: wanted }, () => discord.put(room, member, wanted));
        }
        await inEffect("before");
        const before = await presence(discord, id, room);
        if (before !== needs) throw new Fault(`presence was ${before}, the case needs ${needs}`);
        // The answer must echo this exact call: its action, room, member, the fixture guild and a nonce no other call used.
        const sent = { action, channel_id: where === "room" ? room : other, member_id: id, guild_id: guild, nonce: randomBytes(16).toString("hex"),
          ...(late ? { hold: true } : {}) };
        const starts = action === "play" && owned[slot] === null;
        if (starts) unsure.add(slot);
        const call = probe(sent.action, sent.channel_id, sent.member_id, sent.nonce, sent.hold);
        // A late case changes Discord only while the call is held, confirms the change, then releases the call.
        const change = late ? await changeWhileHeld({ late, nonce: sent.nonce, call, control, discord, journal, fixture, original, denying }) : undefined;
        const answer = await call;
        if (!echoes(answer, sent)) throw new Fault("the probe's answer is not for this call");
        if (!wellFormed(answer)) throw new Fault("the probe's answer is malformed");
        const takers = isPlayers(answer.players) ? answer.players.filter(({ received }) => received.length) : undefined;
        if (starts && takers?.length === 0) unsure.delete(slot);
        if (starts && takers?.length === 1
          && await holders(sessions, channels).then(({ rooms }) => rooms[slot] === takers[0].identity, () => false)) {
          owned[slot] = takers[0].identity;
          unsure.delete(slot);
        }
        // Confirmed before the later reads, so a stop the run saw taken is not sent again.
        const mine = owned[slot] !== null && (action === "stop" ? stopped(answer, owned[slot], revision)
          : takers?.length === 1 && takers[0].identity === owned[slot]);
        if (action === "stop" && mine) owned[slot] = null;
        if (late === "move") {
          // Still in the room the run moved them to, so the call's last reads found them there.
          change.kept = await discord.voice(member).catch(() => undefined) === other;
          await inEffect("after");
        } else {
          const after = await presence(discord, id, room);
          if (after !== needs) throw new Fault(`presence changed to ${after} during the call`);
          if (late) change.kept = same(overwriteIn(await discord.channel(room), fixture, member), denying(late));
          else await inEffect("after");
        }
        const said = late ? lateOutcome({ ...answer, action }, { ...change, before: queued }, late === "move" ? 0n : late, revision)
          : outcome({ ...answer, action }, deny, revision);
        const result = said === "allowed" && !mine ? "unproven" : said;
        Object.assign(receipt, { presence: needs, ...(late ? { change: result === "unverified" ? "unverified" : "confirmed" } : {}),
          status: answer.status, outcome: result });
        queued = isPlayers(answer.players) ? queues(answer.players) : undefined;
      } catch (failure) {
        receipt.error = failure instanceof Fault ? failure.message : FAILED;
      } finally {
        if (deny || late) {
          const { restored, error } = await restore({ discord, fixture, journal: settled, wait });
          Object.assign(receipt, { restored }, error && { restore_error: error });
        }
      }
      receipt.ok = !receipt.error && receipt.outcome === receipt.expected && receipt.restored !== false;
      receipts.push(receipt);
      // A wrong outcome is evidence; an unverified presence or an unrestored room stops the run.
      if (receipt.error || receipt.restored === false) break;
    }
  } finally {
    receipts.push({ case: "final restore", ...await restore({ discord, fixture, journal, wait }) });
    for (const at of [0, 1]) {
      if (owned[at] === null) continue;
      const stop = async () => {
        await seated(discord, member, channels[at]);
        const sent = { action: "stop", channel_id: channels[at], member_id: member, guild_id: guild, nonce: randomBytes(16).toString("hex") };
        const answer = await probe(sent.action, sent.channel_id, sent.member_id, sent.nonce);
        if (!echoes(answer, sent)) throw new Fault("the probe's answer is not for this call");
        return answer;
      };
      receipts.push({ case: `final stop: room ${at + 1}`, ...await release({ sessions, channels, slot: at, identity: owned[at], stop, revision }) });
    }
    for (const at of [...unsure].sort()) receipts.push({ case: `final stop: room ${at + 1}`, restored: false, error: UNTRUSTED });
  }
  return receipts;
}

// How long before the probe's hold ends the run stops starting a change, so the read-back happens while the play waits.
const MARGIN_MS = 500;
const EXPIRED = "the hold ended before the run could change Discord, so the run changed nothing";

/**
 * Waits until the probe holds `call` at its lookup, reads that the member is still in the fixture room, then journals and
 * makes the late change: the denial `late` names on the member's overwrite, or a move of the member to the other room. A
 * member anywhere else, or nowhere Discord can say, was moved by someone else: the run changes nothing and the case fails.
 * So does a hold with too little of its time left, since a play the probe let go no longer waits for the change.
 * Reads Discord back while the call is still held, and releases it however that went. Answers what it saw; the caller
 * checks the change is still in place after the answer.
 */
async function changeWhileHeld({ late, nonce, call, control, discord, journal, fixture, original, denying }) {
  const { room, other, member } = fixture;
  const seen = { held: false, confirmed: false, kept: false };
  // The call's own failure is reported where it is awaited, not here.
  call.catch(() => {});
  try {
    const asked = Date.now();
    const hold = await control("held", nonce);
    seen.held = hold?.held === true;
    if (!seen.held) return seen;
    // The hold ends on its own before the lookup's deadline: a change made after that is not one the play waited for. Its
    // time left is counted from when the run asked, so a slow answer only shortens it.
    const until = asked + (isCount(hold.remaining_ms) ? hold.remaining_ms : 0) - MARGIN_MS;
    const inTime = () => { if (Date.now() >= until) throw new Fault(EXPIRED); };
    const where = await presence(discord, member, room);
    if (where !== "room") throw new Fault(`presence was ${where} while the play was held, so the run changed nothing`);
    if (late === "move") {
      inTime();
      await journaled(journal, { room, member, original, applied: null, moved: other }, () => discord.move(member, other));
      seen.confirmed = await discord.voice(member).catch(() => undefined) === other;
    } else {
      if (!same(overwriteIn(await discord.channel(room), fixture, member), original)) throw new Fault(KEPT.changed);
      inTime();
      await journaled(journal, { room, member, original, applied: denying(late) }, () => discord.put(room, member, denying(late)));
      seen.confirmed = same(overwriteIn(await discord.channel(room), fixture, member), denying(late));
    }
    return seen;
  } finally {
    // Released and settled before anything else runs, so no other call shares this one's trace.
    await control("release", nonce).catch(() => {});
    await call.then(() => {}, () => {});
  }
}

/**
 * Two rooms on a pool of two, then a third. Each step names its room and caller by their place in the fixture's `rooms`
 * and `members` (each member sits in the room at their own place) and the outcome either revision must give.
 */
export const CAPACITY = [
  { name: "room 1, permitted: play", room: 0, member: 0, action: "play", expect: "allowed" },
  { name: "room 2, permitted: play", room: 1, member: 1, action: "play", expect: "allowed" },
  { name: "room 1: pause", room: 0, member: 0, action: "pause", expect: "allowed" },
  { name: "room 2: pause", room: 1, member: 1, action: "pause", expect: "allowed" },
  { name: "room 2's member: resume in room 1", room: 0, member: 1, action: "resume", expect: "absent" },
  { name: "room 3 with both players busy: play", room: 2, member: 2, action: "play", expect: "busy" },
  { name: "room 1 after the refused start: resume", room: 0, member: 0, action: "resume", expect: "allowed" },
  { name: "room 2 after the refused start: resume", room: 1, member: 1, action: "resume", expect: "allowed" },
  { name: "room 1: stop", room: 0, member: 0, action: "stop", expect: "allowed" },
  { name: "room 2: stop", room: 1, member: 1, action: "stop", expect: "allowed" },
];

/**
 * Runs CAPACITY on rooms that have no session and players that hold no queue, then stops every room it started. A room is
 * the run's only from a play whose answer names the one player that took it and every queue as it should be; the run
 * records that player and, before each later step and the final stop, reads that the room is still bound to it, so it
 * never controls a player it did not start. A stop clears the room only when its recorded player took exactly that stop
 * and emptied its queue; otherwise the room stays for the final stop, which counts only that answer or a read showing
 * the room unbound and its player's queue empty. A room bound to any other player is left as it is and reported, and so
 * is a room whose play reached a player the run cannot name. Beyond each outcome, the players must keep rooms apart: an
 * allowed step is taken by exactly one player, a first play by a player no other room holds and anything later by that
 * room's player; anything else is taken by none. Every queue but the taker's stays as it was, the taker's grows by a play
 * and empties on a stop, so a refused start never displaces or adds to a running room. The run writes nothing to Discord.
 */
export async function runCapacity({ revision, fixture, probe, sessions, discord }) {
  const { guild, rooms, members } = fixture;
  const unique = (list) => Array.isArray(list) && list.length === 3 && list.every(snowflake) && new Set(list).size === 3;
  const [server, ...answers] = unique(rooms) ? await Promise.all([discord.guild(guild), ...rooms.map((room) => discord.channel(room))]).catch(() => []) : [];
  let whole = server?.id === guild && server.name === STAGING_NAME && unique(members) && !members.some((member) => rooms.includes(member));
  try { if (whole) answers.forEach((answer, at) => voiceRoom(answer, guild, rooms[at])); } catch { whole = false; }
  if (!whole) return [{ case: "preflight", ok: false, error: "the fixture guild and rooms are not TWO Staging's voice rooms with whole permission data" }];
  const taken = await busy(sessions, rooms);
  if (taken) return [{ case: "preflight", ok: false, error: taken }];
  const receipts = [];
  // The player the run started in each room and has not confirmed stopped, the rooms whose play reached a player the run
  // cannot name, and each player's queue after the last answer (empty before the first, as the preflight read).
  const owned = [null, null, null];
  const unsure = new Set();
  let before;
  const call = async (room, member, action) => {
    const sent = { action, channel_id: rooms[room], member_id: members[member], guild_id: guild, nonce: randomBytes(16).toString("hex") };
    const answer = await probe(sent.action, sent.channel_id, sent.member_id, sent.nonce);
    if (!echoes(answer, sent)) throw new Fault("the probe's answer is not for this call");
    if (!wellFormed(answer) || !isPlayers(answer.players)) throw new Fault("the probe's answer is malformed");
    return answer;
  };
  try {
    for (const { name, room, member, action, expect } of CAPACITY) {
      const needs = room === member ? "room" : "elsewhere";
      const receipt = { case: name, action, expected: expect };
      try {
        if ((await holders(sessions, rooms)).rooms[room] !== owned[room]) throw new Fault(notOurs(room, "the run sent nothing"));
        const where = await presence(discord, members[member], rooms[room]);
        if (where !== needs) throw new Fault(`presence was ${where}, the case needs ${needs}`);
        if (action === "play" && owned[room] === null) unsure.add(room);
        const answer = await call(room, member, action);
        const result = outcome({ ...answer, action }, 0n, revision);
        const takers = answer.players.filter(({ received }) => received.length);
        const taker = takers.length === 1 && result === "allowed" ? takers[0].identity : null;
        const held = owned[room], others = owned.filter((identity, at) => at !== room && identity !== null);
        const rightPlayer = result === "allowed"
          ? taker !== null && (held === null ? action === "play" && !others.includes(taker) : taker === held)
          : takers.length === 0;
        const was = before?.split(",").map(Number) ?? answer.players.map(() => 0);
        const queuesKept = answer.players.length === was.length && answer.players.every(({ identity, queued }) =>
          queued === (identity !== taker ? was[identity - 1] : action === "play" ? was[identity - 1] + 1 : action === "stop" ? 0 : was[identity - 1]));
        if (unsure.has(room) && (takers.length === 0 || rightPlayer && queuesKept)) {
          unsure.delete(room);
          if (takers.length) owned[room] = taker;
        }
        if (action === "stop" && held !== null && stopped(answer, held, revision) && queuesKept) owned[room] = null;
        before = queues(answer.players);
        const after = await presence(discord, members[member], rooms[room]);
        if (after !== needs) throw new Fault(`presence changed to ${after} during the call`);
        Object.assign(receipt, { presence: needs, status: answer.status, outcome: rightPlayer && queuesKept ? result : "unproven", player: taker });
      } catch (failure) {
        receipt.error = failure instanceof Fault ? failure.message : FAILED;
      }
      receipt.ok = !receipt.error && receipt.outcome === receipt.expected;
      receipts.push(receipt);
      if (receipt.error) break;
    }
  } finally {
    // Each room still the run's is stopped by its own member, and only while it is bound to the player the run started.
    for (const room of [0, 1, 2]) {
      if (owned[room] === null) continue;
      const restored = await release({ sessions, channels: rooms, slot: room, identity: owned[room], stop: async () => (await seated(discord, members[room], rooms[room]), call(room, room, "stop")), revision });
      receipts.push({ case: `final stop: room ${room + 1}`, ...restored });
    }
    for (const room of [...unsure].sort()) receipts.push({ case: `final stop: room ${room + 1}`, restored: false, error: UNTRUSTED });
  }
  return receipts;
}

/**
 * Ends every session the run `journal` names started, then reads the fixture rooms (`channels`) back. A run writes its
 * name there before its first call to the probe, so without one there is nothing to end. The probe ends only sessions that
 * run alone started and refuses the run from then on, so a play still on its way when the run was killed cannot start
 * after this. Music left in a fixture room after that is someone else's: it is left playing and the cleanup fails. The
 * name is cleared only once the rooms read empty, so this can be run again until they do.
 */
async function endSessions({ send, sessions, journal, channels }) {
  try {
    const saved = await journal.read().catch(() => ({}));
    if (saved !== null && !/^[a-f0-9]{32}$/.test(saved.run)) throw new Fault("the run's name could not be read, so its sessions were left as they are");
    if (!send) {
      if (saved === null) return { restored: true };
      throw new Fault("the run may have left sessions, and there is no probe to end them with");
    }
    if (saved !== null) {
      const sent = { action: "end", run: saved.run, nonce: randomBytes(16).toString("hex") };
      const answer = await send(sent, 60_000);
      if (!echoes(answer, sent) || !isCount(answer.shared) || !isCount(answer.running)) throw new Fault("the probe's answer to the end is malformed");
      if (answer.shared) throw new Fault("a session the run started also holds someone else's music, so it was left playing");
      if (answer.running) throw new Fault("a session the run started is still bound to its room");
    }
    const { rooms } = await holders(sessions, channels);
    if (rooms.some((identity) => identity !== null)) throw new Fault("a fixture room holds a session the run is not known to have started, so it was left playing");
    await journal.clear();
    return { restored: true };
  } catch (failure) {
    return { restored: false, error: failure instanceof Fault ? failure.message : FAILED };
  }
}

/** A journal file the workflow's cleanup step reads if the run is cut off; it holds IDs, so it never reaches a log. */
export function fileJournal(path) {
  return {
    // Only a missing file means "nothing to restore"; anything unreadable or unparseable throws. restore checks the snapshot.
    read: async () => {
      const text = await readFile(path, "utf8").catch((error) => { if (error?.code === "ENOENT") return null; throw error; });
      return text === null ? null : JSON.parse(text) ?? {};
    },
    // Renamed into place, so a run killed while it writes leaves the last whole snapshot.
    write: async (state) => {
      await writeFile(`${path}.new`, JSON.stringify(state), { mode: 0o600 });
      await rename(`${path}.new`, path);
    },
    clear: () => rm(path, { force: true }),
  };
}

/** The admin identity's Discord calls. `send` is the fetch to use: a test passes one the probe does not record. */
export function discordClient(token, guild, send = (url, init) => fetch(url, init)) {
  const api = (path, init = {}) => send(`https://discord.com/api/v10${path}`, {
    ...init, redirect: "manual", signal: AbortSignal.timeout(10_000),
    headers: { authorization: `Bot ${token}`, "content-type": "application/json", "x-audit-log-reason": "TWO Staging B3 music permission probe" },
  });
  const json = async (response) => {
    if (response.status !== 200) throw new Fault(`discord answered ${response.status}`);
    return response.json();
  };
  // A 5xx or a redirect says nothing about whether the change was made.
  const refused = (what, { status }) => new (status >= 400 && status < 500 ? Refused : Fault)(`${what} (${status})`);
  return {
    guild: async (id) => json(await api(`/guilds/${id}`)),
    channel: async (id) => json(await api(`/channels/${id}`)),
    put: async (room, member, { allow, deny }) => {
      const response = await api(`/channels/${room}/permissions/${member}`, { method: "PUT", body: JSON.stringify({ type: 1, allow, deny }) });
      if (response.status !== 204) throw refused("overwrite refused", response);
    },
    move: async (member, channel) => {
      const response = await api(`/guilds/${guild}/members/${member}`, { method: "PATCH", body: JSON.stringify({ channel_id: channel }) });
      if (response.status !== 200 && response.status !== 204) throw refused("move refused", response);
    },
    remove: async (room, member) => {
      const response = await api(`/channels/${room}/permissions/${member}`, { method: "DELETE" });
      if (response.status !== 204 && response.status !== 404) throw new Fault(`overwrite removal refused (${response.status})`);
    },
    // In no voice channel only when Discord says Unknown Voice State (10065), in a room only when it names this member, the
    // fixture guild and the room's ID. Any other answer is unknown and throws.
    voice: async (member) => {
      const response = await api(`/guilds/${guild}/voice-states/${member}`);
      if (response.status === 404 && (await response.json().catch(() => null))?.code === 10065) return null;
      const state = await json(response);
      if (state?.user_id !== member || state.guild_id !== guild || !snowflake(state.channel_id)) throw new Fault("incomplete voice state");
      return state.channel_id;
    },
  };
}

// The longest the probe gives a play to start (its held plays' `expires_at_ms`).
const PLAY_MS = 30_000;

/**
 * `run` (CASES) and `move` (MOVE_CASES) need PROBE_URL, PROBE_KEY, B3_REVISION and B3_FIXTURE with guild, room, other,
 * member and absent. `capacity` needs the same but a B3_FIXTURE with guild, three rooms and their three members, and a
 * probe serving a pool of two.
 * `restore` cleans up after any of them, however it ended. It ends the sessions the run left (see `endSessions`), which
 * needs PROBE_URL and PROBE_KEY while the probe is armed, then puts the room's settings back. It needs B3_FIXTURE's guild,
 * room and other room, and the member (the listener), or after `capacity` its three rooms. A journal must name that room and
 * that member before its snapshot is restored. Without one, that member must not be denied what the cases deny.
 * All need ADMIN_TOKEN and B3_JOURNAL. Every player is synthetic: receipts prove Discord's answers and the Worker's, never audio.
 */
export async function main(mode, env = process.env, wait = sleep) {
  const { PROBE_URL, PROBE_KEY, B3_FIXTURE, ADMIN_TOKEN, B3_REVISION, B3_JOURNAL } = env;
  // A parse error quotes the text it failed on, which holds IDs: a malformed fixture is a configuration error, said plainly.
  const fixture = (() => { try { return JSON.parse(B3_FIXTURE ?? "null"); } catch { return null; } })();
  const channels = fixture?.rooms ?? [fixture?.room, fixture?.other];
  if (!ADMIN_TOKEN || !B3_JOURNAL || !snowflake(fixture?.guild) || !Array.isArray(channels) || channels.length < 2 || !channels.every(snowflake)) {
    console.error("b3: incomplete configuration");
    return 2;
  }
  const discord = discordClient(ADMIN_TOKEN, fixture.guild), journal = fileJournal(B3_JOURNAL);
  // The run's name, kept apart from the room's settings: each is cleared only when its own cleanup is proven.
  const run = randomBytes(16).toString("hex"), named = fileJournal(`${B3_JOURNAL}.run`);
  const armed = PROBE_URL?.startsWith("https://") && /^[a-f0-9]{64}$/.test(PROBE_KEY ?? "");
  const send = async (body, timeout = 30_000) => {
    const response = await fetch(`${PROBE_URL}/b3-probe`, { method: "POST", redirect: "manual", signal: AbortSignal.timeout(timeout),
      headers: { authorization: `Bearer ${PROBE_KEY}`, "content-type": "application/json", "x-b3-run": run }, body: JSON.stringify(body) });
    if (response.status !== 200) throw new Fault(`probe answered ${response.status}`);
    return response.json();
  };
  const sessions = (channels, nonce) => send({ action: "rooms", channels, nonce });
  const ended = () => endSessions({ send: armed && send, sessions, journal: named, channels });
  if (mode === "restore") {
    // Sessions first: putting the settings back would let a play the killed run left waiting start. If the probe did not
    // confirm the run is over, that play is given time to run out before the settings change.
    const over = await ended();
    console.log(JSON.stringify({ case: "cleanup sessions", ...over }));
    if (!over.restored) await wait(PLAY_MS);
    const result = await restore({ discord, journal, fixture: { guild: fixture.guild, room: fixture.room, member: fixture.member }, wait });
    console.log(JSON.stringify({ case: "cleanup restore", ...result }));
    return result.restored && over.restored ? 0 : 1;
  }
  const capacity = mode === "capacity";
  if (!armed || (B3_REVISION !== "baseline" && B3_REVISION !== "candidate")
    || !["run", "move", "capacity"].includes(mode)
    || !(capacity ? ["rooms", "members"].every((key) => Array.isArray(fixture[key]) && fixture[key].every(snowflake))
      : ["room", "other", "member", "absent"].every((key) => snowflake(fixture[key])))) {
    console.error("b3: incomplete configuration");
    return 2;
  }
  // A held play waits for the run's change and release, so it gets the probe's whole hold on top of the usual time.
  const probe = (action, channel_id, member_id, nonce, hold) => send({ action, channel_id, member_id, nonce, ...(hold ? { hold } : {}) }, hold ? 60_000 : 30_000);
  const control = (action, nonce) => send({ action, nonce });
  // A record an earlier run left is the only way to undo it, and its denial would read as the room's own settings.
  const clean = await Promise.all([journal.read(), named.read()]).then((left) => left.every((saved) => saved === null), () => false);
  if (!clean) {
    console.log(JSON.stringify({ revision: B3_REVISION, player: "synthetic", receipts: [{ case: "preflight", ok: false, error: "an earlier run was not cleaned up, so the run touched nothing: run restore first" }] }, null, 2));
    return 1;
  }
  await named.write({ run });
  const receipts = capacity ? await runCapacity({ revision: B3_REVISION, fixture, probe, sessions, discord })
    : await runCases({ revision: B3_REVISION, fixture, probe, control, sessions, discord, journal, cases: mode === "move" ? MOVE_CASES : CASES,
      note: console.error, wait });
  receipts.push({ case: "final sessions", ...await ended() });
  console.log(JSON.stringify({ revision: B3_REVISION, player: "synthetic", receipts }, null, 2));
  return receipts.every((receipt) => receipt.ok ?? receipt.restored) ? 0 : 1;
}

// Anything main did not catch may quote an ID or an answer, and the job log is kept: print a fixed line instead.
if (import.meta.url === `file://${process.argv[1]}`) {
  process.exit(await main(process.argv[2]).catch(() => (console.error("b3: the command failed"), 1)));
}
