// Live transports for the protected staging self-move proof. Fixture, session and
// observer values come from protected secrets at run time and never reach a log.
import { lstatSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { stagingUse } from "./staging-use.mjs";
import { bindStagingVoiceSession } from "./staging-voice-session.mjs";
import { stagingVoiceWebQualified } from "./staging-voice-web-handoff.mjs";

const STAGING_ORIGIN = "https://next.togetherweown.com";
const SESSION_URL = `${STAGING_ORIGIN}/__probe/voice-move/session`;
const MOVE_URL = `${STAGING_ORIGIN}/__probe/voice-move`;
const SESSION_COOKIE = "__Host-two_session";
const DISCORD_API = "https://discord.com/api/v10";
const USER_AGENT = "DiscordBot (https://github.com/TogetherWeOwn/two-bot-next, 1)";
const MAX_MOVE_BYTES = 1024;
const MAX_DISCORD_BYTES = 256 * 1024;
const UNKNOWN_VOICE_STATE = 10065;
const ADMINISTRATOR = 1n << 3n;
const VIEW_CHANNEL = 1n << 10n;
const READ_MESSAGE_HISTORY = 1n << 16n;
const CONNECT = 1n << 20n;
const DEPARTURE_POLL_MS = 1000;
const MAX_RECEIPT_FILE_BYTES = 64 * 1024;
// The control bearer goes only to the staging Worker the Web transport also pins.
const STAGING_WORKER_ORIGINS = ["https://two-bot-next-staging.5150.workers.dev", "https://two-bot-next-staging.5150.workers.dev/"];
const liveInputs = new WeakSet();
// Captured at load: a later process-wide mock of fetch or the clock cannot pass as live.
const REAL_FETCH = globalThis.fetch;
const REAL_NOW = Date.now;
const deepFreeze = (value) => {
  if (value !== null && typeof value === "object") Object.values(value).forEach(deepFreeze);
  return Object.freeze(value);
};
const CHECKPOINT_MS = 20_000;
const DISCORD_TIME = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,6})?(?:Z|[+-]\d{2}:\d{2})$/;

const snowflake = (value) => typeof value === "string" && /^[1-9][0-9]{0,19}$/.test(value)
  && BigInt(value) < 2n ** 64n;
const bits = (value) => {
  if (typeof value !== "string" || !/^[0-9]{1,20}$/.test(value)) throw unconfirmed();
  return BigInt(value);
};
const unconfirmed = () => new Error("staging_voice_move_live_unconfirmed");
const refuse = () => { throw unconfirmed(); };

async function readBounded(response, limit, signal) {
  const reader = response.body?.getReader();
  if (!reader) return "";
  const chunks = [];
  let bytes = 0;
  try {
    for (let next = await reader.read(); !next.done; next = await reader.read()) {
      signal?.throwIfAborted();
      if ((bytes += next.value.byteLength) > limit) throw unconfirmed();
      chunks.push(next.value);
    }
    signal?.throwIfAborted();
  } finally {
    void reader.cancel().catch(() => {});
  }
  return new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks));
}

// JSON.parse keeps only the last duplicate key. Refuse any body whose wire keys collapsed.
function parseStrict(text) {
  const body = JSON.parse(text);
  const wireKeys = Array.from(text.matchAll(/"(?:[^"\\]|\\[\s\S])*"(\s*:)?/g)).filter((token) => token[1]).length;
  if (wireKeys !== parsedKeyCount(body)) throw unconfirmed();
  return body;
}

function parsedKeyCount(value) {
  if (value === null || typeof value !== "object") return 0;
  const children = Object.values(value).reduce((sum, child) => sum + parsedKeyCount(child), 0);
  return children + (Array.isArray(value) ? 0 : Object.keys(value).length);
}

/** The fixture member's staging Web session. `request` serves only the companion and returns
 * the unmodified Fetch response; `move` submits one destination-only self-move, never retried. */
export function stagingVoiceWebSession({ discordId, cookie, fetch = globalThis.fetch }) {
  // The signed cookie value only: no separators, whitespace or attributes.
  if (!snowflake(discordId) || typeof cookie !== "string" || !/^[\x21\x23-\x2b\x2d-\x3a\x3c-\x5b\x5d-\x7e]{16,4096}$/.test(cookie)
    || typeof fetch !== "function") throw unconfirmed();
  const header = `${SESSION_COOKIE}=${cookie}`;
  const send = (url, { method, headers: given, body, signal, cache, duplex }) => {
    const headers = new Headers(given);
    headers.set("cookie", header);
    // Allowlisted options only (no caller dispatcher), and never follow a redirect with the cookie.
    return fetch(url, { method, headers, body, signal, cache, duplex, redirect: "error" });
  };
  return Object.freeze({
    environment: "staging",
    origin: STAGING_ORIGIN,
    discordId,
    request(url, init) {
      if (url !== SESSION_URL) throw unconfirmed();
      return send(url, init);
    },
    async move({ channelId, signal }) {
      if (!snowflake(channelId)) throw unconfirmed();
      // A one-shot stream body cannot be replayed, so Fetch can never resend the move (for example after a 421).
      const response = await send(MOVE_URL, {
        method: "POST", headers: { origin: STAGING_ORIGIN, accept: "application/json", "content-type": "application/json" },
        body: new Blob([JSON.stringify({ channel_id: channelId })]).stream(), duplex: "half", cache: "no-store", signal,
      }).catch(() => {
        signal?.throwIfAborted();
        throw unconfirmed();
      });
      const mediaType = response.headers.get("content-type")?.split(";", 1)[0].trim().toLowerCase();
      if (response.url !== MOVE_URL || response.redirected !== false || response.headers.has("set-cookie")
        || mediaType !== "application/json") {
        void response.body?.cancel().catch(() => {});
        return { status: response.status, body: null };
      }
      const body = await readBounded(response, MAX_MOVE_BYTES, signal).then(parseStrict).catch(() => {
        signal?.throwIfAborted();
        return null;
      });
      return { status: response.status, body };
    },
  });
}

// One failed read cancels its siblings so none outlives the checkpoint.
function together(outer, start) {
  const controller = new AbortController();
  const signal = outer ? AbortSignal.any([outer, controller.signal]) : controller.signal;
  return Promise.all(start(signal)).finally(() => controller.abort());
}

/** Effective member permissions in one guild channel, per Discord's documented order. */
export function memberChannelPermissions({ guild, member, channel, discordId, now }) {
  if (guild.owner_id === discordId) return { admin: true, permissions: 0n };
  const roles = new Map(guild.roles.map((role) => [role.id, bits(role.permissions)]));
  if (roles.size !== guild.roles.length) throw unconfirmed();
  const everyone = roles.get(guild.id);
  if (everyone === undefined) throw unconfirmed();
  let base = everyone;
  for (const id of member.roles) {
    // A role missing from the guild read is an incomplete response, not zero permissions.
    if (!roles.has(id)) throw unconfirmed();
    base |= roles.get(id);
  }
  if ((base & ADMINISTRATOR) !== 0n) return { admin: true, permissions: base };

  const overwrites = channel.permission_overwrites;
  // An unreadable overwrite could hide a deny. Refuse it rather than skip it.
  if (!Array.isArray(overwrites) || !overwrites.every((entry) => (entry?.type === 0 || entry?.type === 1)
    && snowflake(entry.id)) || new Set(overwrites.map((entry) => entry.id)).size !== overwrites.length) throw unconfirmed();
  const apply = (value, overwrite) => overwrite ? (value & ~bits(overwrite.deny)) | bits(overwrite.allow) : value;
  let permissions = apply(base, overwrites.find((entry) => entry.type === 0 && entry.id === guild.id));
  const roleOverwrites = overwrites.filter((entry) => entry.type === 0 && entry.id !== guild.id
    && member.roles.includes(entry.id));
  const combine = (field) => roleOverwrites.reduce((sum, entry) => sum | bits(entry[field]), 0n);
  permissions = (permissions & ~combine("deny")) | combine("allow");
  permissions = apply(permissions, overwrites.find((entry) => entry.type === 1 && entry.id === discordId));
  // A timed-out member keeps only view and history. Discord sends null for no timeout; refuse anything unreadable.
  const until = member.communication_disabled_until;
  const timeout = typeof until === "string" && DISCORD_TIME.test(until) ? Date.parse(until) : until === null ? 0 : NaN;
  if (until !== null && !(timeout > 0)) throw unconfirmed();
  if (timeout > now) permissions &= VIEW_CHANNEL | READ_MESSAGE_HISTORY;
  return { admin: false, permissions };
}

/** Read-only Discord REST observer pinned to the fixture, using a bot other than the one under
 * test. `announce` receives fixed checkpoint names only, for the member's custodian. */
export function stagingVoiceDiscordObserver({ fixture, token, fetch = globalThis.fetch, now = Date.now,
  announce = () => {}, pause = (ms, signal) => sleep(ms, undefined, { signal }) }) {
  const { guildId, discordId } = fixture ?? {};
  const channelIds = Object.freeze([...(fixture?.channelIds ?? [])]);
  if (fixture?.environment !== "staging" || ![guildId, discordId, ...channelIds].every(snowflake)
    || channelIds.length !== 2 || typeof token !== "string" || !/^[\x21-\x7e]{50,200}$/.test(token)) throw unconfirmed();

  async function get(path, signal, { allowUnknownVoiceState = false } = {}) {
    // Transport and parser errors can echo private values. Report only the fixed refusal.
    const response = await fetch(`${DISCORD_API}${path}`, { redirect: "error", cache: "no-store", signal,
      headers: { authorization: `Bot ${token}`, "user-agent": USER_AGENT, accept: "application/json" } }).catch(refuse);
    // A collapsed duplicate key (for example two error codes) is not evidence.
    const body = await readBounded(response, MAX_DISCORD_BYTES, signal).then(parseStrict).catch(refuse);
    if (response.status === 404 && allowUnknownVoiceState && body?.code === UNKNOWN_VOICE_STATE) return null;
    if (response.status !== 200 || body === null || typeof body !== "object") throw unconfirmed();
    return body;
  }

  async function connectedChannel(signal) {
    const state = await get(`/guilds/${guildId}/voice-states/${discordId}`, signal, { allowUnknownVoiceState: true });
    if (state === null) return null;
    // Only Discord's Unknown Voice State reply confirms a disconnect. Occupancy
    // outside the fixture rooms is not evidence for this proof.
    if (state.user_id !== discordId || (state.guild_id !== undefined && state.guild_id !== guildId)
      || !channelIds.includes(state.channel_id)) throw unconfirmed();
    return state.channel_id;
  }

  async function read(channelId, outer) {
    if (!channelIds.includes(channelId)) throw unconfirmed();
    const [guild, member, channel, connectedChannelId] = await together(outer, (signal) => [
      get(`/guilds/${guildId}`, signal),
      get(`/guilds/${guildId}/members/${discordId}`, signal),
      get(`/channels/${channelId}`, signal),
      connectedChannel(signal),
    ]);
    outer?.throwIfAborted();
    const at = now();
    if (guild.id !== guildId || !Array.isArray(guild.roles) || member.user?.id !== discordId
      || !Array.isArray(member.roles) || channel.id !== channelId || channel.guild_id !== guildId
      || !Array.isArray(channel.permission_overwrites)) throw unconfirmed();
    const { admin, permissions } = memberChannelPermissions({ guild, member, channel, discordId, now: at });
    const canConnect = admin || ((permissions & VIEW_CHANNEL) !== 0n && (permissions & CONNECT) !== 0n);
    return {
      guildId, discordId, channelId, channelType: channel.type, connectedChannelId, canConnect,
      observedAt: new Date(at).toISOString(),
    };
  }

  return Object.freeze({
    async readChannels({ signal } = {}) {
      if (!(signal instanceof AbortSignal)) throw unconfirmed();
      const [source, destination] = await together(signal, (both) => channelIds.map((id) => read(id, both)));
      return { source, destination };
    },
    async observe({ checkpoint, channelId, signal: given } = {}) {
      // The caller's deadline bounds every read; the adapter caps a checkpoint at 20 seconds too.
      if (!(given instanceof AbortSignal)) throw unconfirmed();
      const signal = AbortSignal.any([given, AbortSignal.timeout(CHECKPOINT_MS)]);
      announce(checkpoint);
      // At before:not_connected the custodian disconnects the member. Wait within this checkpoint's budget.
      while (checkpoint === "before:not_connected" && await connectedChannel(signal) !== null) {
        await pause(DEPARTURE_POLL_MS, signal);
      }
      return read(channelId, signal);
    },
  });
}

function lastRow(path) {
  const stat = lstatSync(path);
  if (!stat.isFile() || stat.size > MAX_RECEIPT_FILE_BYTES) throw unconfirmed();
  const rows = readFileSync(path, "utf8").trimEnd().split("\n");
  return JSON.parse(rows.at(-1));
}

function protectedJson(env, name) {
  const value = env[name];
  if (typeof value !== "string" || value.length === 0 || value.length > 16384) throw unconfirmed();
  return deepFreeze(JSON.parse(value));
}

/**
 * Bind the protected live inputs for `runStagingVoiceMoveEntry`. Secrets carry
 * the fixture, the member's Web session, the observer token, the independent
 * Web revision pin and Web Operations' qualification with its soak receipt.
 * The prior rehearsal's retained lease artifact supplies the prior receipts.
 */
export function bindLiveStagingVoiceMoveProvider(env, { fetch = REAL_FETCH, now = REAL_NOW,
  announce = () => {}, control } = {}) {
  return () => {
    const fixture = protectedJson(env, "STAGING_VOICE_MOVE_FIXTURE");
    const expectedRevision = protectedJson(env, "STAGING_VOICE_MOVE_WEB_REVISION");
    const qualification = protectedJson(env, "STAGING_VOICE_MOVE_WEB_QUALIFICATION");
    const soakReceipt = protectedJson(env, "STAGING_VOICE_MOVE_WEB_SOAK_RECEIPT");
    if (!stagingVoiceWebQualified(expectedRevision, qualification, soakReceipt, now)) throw unconfirmed();

    const previous = env.STAGING_VOICE_MOVE_PREVIOUS_DIR;
    if (typeof previous !== "string" || previous.length === 0) throw unconfirmed();
    const previousReady = lastRow(join(previous, "staging-voice-move-start.jsonl"));
    const previousOff = lastRow(join(previous, "staging-voice-move-stop.jsonl"));

    const url = env.STAGING_WORKER_URL;
    const token = env.OWNERSHIP_CONTROL_TOKEN;
    if (!STAGING_WORKER_ORIGINS.includes(url)) throw unconfirmed();
    const session = stagingVoiceWebSession({ discordId: fixture.discordId, cookie: env.STAGING_VOICE_MOVE_WEB_SESSION, fetch });
    const companion = bindStagingVoiceSession({ session, fixture, expectedRevision });
    const inputs = {
      fixture,
      expectedRevision,
      previousReady,
      previousOff,
      // The move reply carries no revision, so re-confirm the pinned Web revision right before each move.
      webSession: Object.freeze({ ...session, async move(request) {
        await companion.readCurrent({ signal: request.signal });
        return session.move(request);
      } }),
      observer: stagingVoiceDiscordObserver({
        fixture, token: env.STAGING_VOICE_MOVE_OBSERVER_TOKEN, fetch, now, announce,
      }),
      control: control ?? ((args) => stagingUse({ ...args, url, token }, REAL_FETCH, undefined, REAL_NOW)),
      now,
    };
    // Only real transports count as live evidence. Injected fakes stay mock.
    // Frozen before branding, so no adapter can be swapped on a live-marked object.
    Object.freeze(inputs);
    if (fetch === REAL_FETCH && control === undefined && now === REAL_NOW) liveInputs.add(inputs);
    return inputs;
  };
}

/** True only for inputs this module's provider built over the real transports. */
export function isLiveStagingVoiceMoveInputs(inputs) {
  return liveInputs.has(inputs);
}
