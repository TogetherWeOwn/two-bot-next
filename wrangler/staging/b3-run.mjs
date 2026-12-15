// Runs the B3 cases against the probe (b3-probe.ts) and puts the fixture room back as it found it.
// Receipts carry case names, statuses and outcomes only, never a room, member or guild ID.
import { randomBytes } from "node:crypto";
import { readFile, rm, writeFile } from "node:fs/promises";

const VIEW = 1n << 10n, CONNECT = 1n << 20n, APP_COMMANDS = 1n << 31n;
export const STAGING_NAME = "TWO Staging";
const VOICE = [2, 13];

/**
 * Each case: the member who calls (`present` sits in the fixture room, `absent` is in no voice channel), the room the call
 * names, an overwrite the run adds for the present member, and the outcome each revision must give:
 * allowed, refused, absent (see `outcome`), busy, or none (no session).
 */
const actions = (name, deny, baseline, candidate) => ["play", "resume", "previous"].map((action) =>
  ({ name: `${name}: ${action}`, member: "present", room: "room", deny, action, expect: { baseline, candidate } }));
export const CASES = [
  ...actions("present, permitted", 0n, "allowed", "allowed"),
  ...actions("present, Use Application Commands denied", APP_COMMANDS, "allowed", "refused"),
  ...actions("present, Connect denied", CONNECT, "allowed", "refused"),
  // Last of the overwrites: Discord may drop a member from a room they can no longer see, which fails the presence check.
  ...actions("present, View Channel denied", VIEW, "allowed", "refused"),
  { name: "present elsewhere: play in the other room", member: "present", room: "other", deny: 0n, action: "play",
    expect: { baseline: "busy", candidate: "absent" } },
  { name: "in no voice channel: play", member: "absent", room: "room", deny: 0n, action: "play", expect: { baseline: "absent", candidate: "absent" } },
  { name: "in no voice channel: resume", member: "absent", room: "room", deny: 0n, action: "resume", expect: { baseline: "absent", candidate: "absent" } },
  { name: "present, permitted: stop", member: "present", room: "room", deny: 0n, action: "stop", expect: { baseline: "allowed", candidate: "allowed" } },
  { name: "after stop: resume", member: "present", room: "room", deny: 0n, action: "resume", expect: { baseline: "none", candidate: "none" } },
];

/** A failure the runner described itself. Its message names no ID and quotes no answer, so a receipt may carry it. */
class Fault extends Error {}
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

/** Why a restore wrote nothing, or what it could not confirm: fixed sentences, so a receipt may carry them. */
const KEPT = {
  journal: "the journal is not a snapshot of the fixture room's listener",
  changed: "the listener's overwrite was changed outside the run, so it was left as it is",
  unread: "the journal or the room could not be read",
  differs: "the room did not read back as the snapshot after the write",
};

/**
 * Undoes the run's own change to the listener's overwrite on the fixture room, and only that. The journal holds the
 * fixture room, the listener, the overwrite the run found (`original`) and the one it last wrote or is about to write
 * (`applied`, null when nothing of the run's is in place). The room is read first: if it holds `original` nothing is
 * written; if it holds `applied` the original is written back and read back. Any other value is someone else's change:
 * nothing is written and the journal is kept. The journal is also kept, without a write, when it cannot be read or is
 * not a whole snapshot of the room and listener the caller names (`fixture`, known apart from the journal), or when the
 * room's answer is not whole. Answers { restored } and, when not restored, a fixed `error`. Safe to run again.
 * Discord has no conditional write, so a change made between the read and the write is still overwritten.
 */
export async function restore({ discord, journal, fixture }) {
  try {
    // Only a missing journal (null) means nothing to restore; any other value must be a whole snapshot.
    const saved = await journal.read();
    if (saved === null) return { restored: true };
    const { room, member, original, applied } = saved;
    if (!snowflake(fixture.room) || room !== fixture.room || !snowflake(fixture.member) || member !== fixture.member
      || !(original === null || isBits(original)) || !(applied === null || isBits(applied))) {
      return { restored: false, error: KEPT.journal };
    }
    const now = async () => overwriteIn(await discord.channel(room), fixture, member);
    const current = await now();
    if (!same(current, original)) {
      if (applied === null || !same(current, applied)) return { restored: false, error: KEPT.changed };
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

/** Checks the fixture is TWO Staging's, snapshots the member's overwrite, then runs every case and restores after each. */
export async function runCases({ revision, fixture, probe, discord, journal }) {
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
  await journal.write({ room, member, original, applied: null });
  // After a case's restore the run has nothing of its own in place, so the journal says so instead of being cleared.
  const settled = { ...journal, clear: () => journal.write({ room, member, original, applied: null }) };
  const receipts = [];
  try {
    for (const { name, member: caller, room: where, deny, action, expect } of CASES) {
      const id = caller === "present" ? member : absent;
      const needs = caller === "present" ? "room" : "none";
      const receipt = { case: name, action, expected: expect[revision] };
      try {
        // The member's overwrite this case needs, read back from Discord before and after the call: a write Discord ignored,
        // applied to someone else or undone during the call fails the case whatever the probe answers.
        const wanted = deny ? { allow: String(BigInt(original?.allow ?? 0) & ~deny), deny: String(BigInt(original?.deny ?? 0) | deny) } : original;
        const inEffect = async (when) => {
          if (!same(overwriteIn(await discord.channel(room), fixture, member), wanted)) throw new Fault(`the case's overwrite was not in effect ${when} the call`);
        };
        if (deny) {
          // The run writes only over the overwrite it found, and journals the write before making it.
          if (!same(overwriteIn(await discord.channel(room), fixture, member), original)) throw new Fault(KEPT.changed);
          await journal.write({ room, member, original, applied: wanted });
          await discord.put(room, member, wanted);
        }
        await inEffect("before");
        const before = await presence(discord, id, room);
        if (before !== needs) throw new Fault(`presence was ${before}, the case needs ${needs}`);
        // The answer must echo this exact call: its action, room, member, the fixture guild and a nonce no other call used.
        const sent = { action, channel_id: where === "room" ? room : other, member_id: id, guild_id: guild, nonce: randomBytes(16).toString("hex") };
        const answer = await probe(sent.action, sent.channel_id, sent.member_id, sent.nonce);
        const echoed = answer?.request;
        if (!echoed || Object.keys(echoed).length !== 5 || !Object.entries(sent).every(([key, value]) => echoed[key] === value)) {
          throw new Fault("the probe's answer is not for this call");
        }
        if (!wellFormed(answer)) throw new Fault("the probe's answer is malformed");
        const after = await presence(discord, id, room);
        if (after !== needs) throw new Fault(`presence changed to ${after} during the call`);
        await inEffect("after");
        Object.assign(receipt, { presence: needs, status: answer.status, outcome: outcome({ ...answer, action }, deny, revision) });
      } catch (failure) {
        receipt.error = failure instanceof Fault ? failure.message : FAILED;
      } finally {
        if (deny) {
          const { restored, error } = await restore({ discord, fixture, journal: settled });
          Object.assign(receipt, { restored }, error && { restore_error: error });
        }
      }
      receipt.ok = !receipt.error && receipt.outcome === receipt.expected && receipt.restored !== false;
      receipts.push(receipt);
      // A wrong outcome is evidence; an unverified presence or an unrestored room stops the run.
      if (receipt.error || receipt.restored === false) break;
    }
  } finally {
    receipts.push({ case: "final restore", ...await restore({ discord, fixture, journal }) });
  }
  return receipts;
}

/** A journal file the workflow's cleanup step reads if the run is cut off; it holds IDs, so it never reaches a log. */
export function fileJournal(path) {
  return {
    // Only a missing file means "nothing to restore"; anything unreadable or unparseable throws. restore checks the snapshot.
    read: async () => {
      const text = await readFile(path, "utf8").catch((error) => { if (error?.code === "ENOENT") return null; throw error; });
      return text === null ? null : JSON.parse(text) ?? {};
    },
    write: (state) => writeFile(path, JSON.stringify(state), { mode: 0o600 }),
    clear: () => rm(path, { force: true }),
  };
}

export function discordClient(token, guild) {
  const api = (path, init = {}) => fetch(`https://discord.com/api/v10${path}`, {
    ...init, redirect: "manual", signal: AbortSignal.timeout(10_000),
    headers: { authorization: `Bot ${token}`, "content-type": "application/json", "x-audit-log-reason": "TWO Staging B3 music permission probe" },
  });
  const json = async (response) => {
    if (response.status !== 200) throw new Fault(`discord answered ${response.status}`);
    return response.json();
  };
  return {
    guild: async (id) => json(await api(`/guilds/${id}`)),
    channel: async (id) => json(await api(`/channels/${id}`)),
    put: async (room, member, { allow, deny }) => {
      const response = await api(`/channels/${room}/permissions/${member}`, { method: "PUT", body: JSON.stringify({ type: 1, allow, deny }) });
      if (response.status !== 204) throw new Fault(`overwrite refused (${response.status})`);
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

/**
 * `run` needs PROBE_URL, PROBE_KEY, B3_REVISION and B3_FIXTURE with guild, room, other, member and absent.
 * `restore` needs B3_FIXTURE's guild and room, and its member (the listener) whenever a journal remains: the journal must
 * name that room and that member before its snapshot is restored.
 * Both need ADMIN_TOKEN and B3_JOURNAL.
 */
export async function main(mode, env = process.env) {
  const { PROBE_URL, PROBE_KEY, B3_FIXTURE, ADMIN_TOKEN, B3_REVISION, B3_JOURNAL } = env;
  // A parse error quotes the text it failed on, which holds IDs: a malformed fixture is a configuration error, said plainly.
  const fixture = (() => { try { return JSON.parse(B3_FIXTURE ?? "null"); } catch { return null; } })();
  if (!ADMIN_TOKEN || !B3_JOURNAL || !snowflake(fixture?.guild) || !snowflake(fixture.room)) {
    console.error("b3: incomplete configuration");
    return 2;
  }
  const discord = discordClient(ADMIN_TOKEN, fixture.guild), journal = fileJournal(B3_JOURNAL);
  if (mode === "restore") {
    const result = await restore({ discord, journal, fixture: { guild: fixture.guild, room: fixture.room, member: fixture.member } });
    console.log(JSON.stringify({ case: "cleanup restore", ...result }));
    return result.restored ? 0 : 1;
  }
  if (!PROBE_URL?.startsWith("https://") || !/^[a-f0-9]{64}$/.test(PROBE_KEY ?? "") || (B3_REVISION !== "baseline" && B3_REVISION !== "candidate")
    || !["room", "other", "member", "absent"].every((key) => snowflake(fixture[key]))) {
    console.error("b3: incomplete configuration");
    return 2;
  }
  const probe = async (action, channel_id, member_id, nonce) => {
    const response = await fetch(`${PROBE_URL}/b3-probe`, { method: "POST", redirect: "manual", signal: AbortSignal.timeout(30_000),
      headers: { authorization: `Bearer ${PROBE_KEY}`, "content-type": "application/json" }, body: JSON.stringify({ action, channel_id, member_id, nonce }) });
    if (response.status !== 200) throw new Fault(`probe answered ${response.status}`);
    return response.json();
  };
  const receipts = await runCases({ revision: B3_REVISION, fixture, probe, discord, journal });
  console.log(JSON.stringify({ revision: B3_REVISION, receipts }, null, 2));
  return receipts.every((receipt) => receipt.ok ?? receipt.restored) ? 0 : 1;
}

// Anything main did not catch may quote an ID or an answer, and the job log is kept: print a fixed line instead.
if (import.meta.url === `file://${process.argv[1]}`) {
  process.exit(await main(process.argv[2]).catch(() => (console.error("b3: the command failed"), 1)));
}
