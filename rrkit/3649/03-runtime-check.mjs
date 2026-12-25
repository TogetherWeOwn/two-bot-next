// Runtime verification harness for two-bot-next PR #3649.
// Runs against either base or head wrangler/ tree via:
//   node --import ./test/cloudflare-loader.mjs <this_script> <wrangler_dir> <label>
// Uses synthetic data only, makes zero network calls, and observes waitUntil liveness,
// unhandled rejections, exact emitted log events, log privacy, and success-path parity.

import { DatabaseSync } from "node:sqlite";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { format } from "node:util";

const [wranglerArg, label] = process.argv.slice(2);
if (!wranglerArg || !label) {
  console.error("Usage: node --import ./test/cloudflare-loader.mjs 03-runtime-check.mjs <wrangler_dir> <label>");
  process.exit(2);
}

const wranglerDir = resolve(wranglerArg);
const loadMod = (rel) => import(pathToFileURL(resolve(wranglerDir, rel)).href);

const { Scrobbler, newPlay } = await loadMod("src/music/scrobbler.ts");
const { GuildMusic } = await loadMod("src/music/guild.ts");
const { interaction } = await loadMod("src/music/interactions.ts");
const { REQUEST_ID_HEADER } = await loadMod("src/request-id.ts");

// Synthetic canaries that must NEVER appear in any emitted log line.
const SYNTH_LB_TOKEN = "lb-synthetic-canary-token-991";
const SYNTH_INTERACTION_TOKEN = "aW50ZXJhY3Rpb246c3ludGhldGlj.synthetic-canary-token-772";
const SYNTH_GUILD = "100000000000000001";
const SYNTH_CHANNEL = "200000000000000001";
const SYNTH_USER = "300000000000000099";
const SYNTH_APP = "400000000000000001";
const SYNTH_MESSAGE = "500000000000000001";
const SYNTH_ROLE = "600000000000000001";
const SYNTH_PRESS_ID = "700000000000000001";
const SYNTH_REQUEST_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const SYNTH_WEBHOOK_URL = `https://discord.com/api/v10/webhooks/${SYNTH_APP}/${SYNTH_INTERACTION_TOKEN}`;
const SYNTH_MSG_TEXT = "synthetic-private-message-body-883";
const SYNTH_TRACK_TITLE = "Synthetic Canary Track 441";
const SYNTH_RAW_ERR = "raw-internal-exception-detail-552";
const PAUSE_ID = "twm:k3v9q2m7x4c8b1n5z6w0:41:pause";
const LYRICS_ID = "twm:k3v9q2m7x4c8b1n5z6w0:41:lyrics";
const SYNCED_LYRICS_ID = "twm:k3v9q2m7x4c8b1n5z6w0:41:synced_lyrics";

const RECORDING_MBID = "10000000-0000-4000-8000-000000000001";
const RELEASE_MBID = "10000000-0000-4000-8000-000000000002";
const ARTIST_MBID = "10000000-0000-4000-8000-000000000003";

const CANARIES = [
  SYNTH_LB_TOKEN,
  SYNTH_INTERACTION_TOKEN,
  SYNTH_WEBHOOK_URL,
  SYNTH_USER,
  SYNTH_MSG_TEXT,
  SYNTH_TRACK_TITLE,
  SYNTH_RAW_ERR,
  "https://discord.com",
  "https://api.listenbrainz.org",
];

const SYNTH_TRACK = {
  artist_name: "Synthetic Artist",
  track_name: SYNTH_TRACK_TITLE,
  release_name: "Synthetic Album",
  additional_info: {
    recording_mbid: RECORDING_MBID,
    release_mbid: RELEASE_MBID,
    artist_mbids: [ARTIST_MBID],
  },
};

const unhandledEvents = [];
process.on("unhandledRejection", (reason) => {
  unhandledEvents.push(reason instanceof Error ? `${reason.name}: ${reason.message}` : String(reason));
});
process.on("rejectionHandled", () => {});

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const hex = (bytes) => Buffer.from(bytes).toString("hex");

function findLeaks(logs) {
  const leaks = [];
  for (const line of logs) {
    for (const canary of CANARIES) {
      if (line.includes(canary)) leaks.push({ canary, line });
    }
  }
  return leaks;
}

async function captureConsole(fn) {
  const origInfo = console.info;
  const origWarn = console.warn;
  const origError = console.error;
  const infos = [];
  const warns = [];
  const errors = [];
  const unhandledBefore = unhandledEvents.length;

  console.info = (...args) => infos.push(format(...args));
  console.warn = (...args) => warns.push(format(...args));
  console.error = (...args) => errors.push(format(...args));
  try {
    const value = await fn();
    return {
      value,
      infos,
      warns,
      errors,
      unhandled: unhandledEvents.slice(unhandledBefore),
      leaks: findLeaks([...infos, ...warns, ...errors]),
    };
  } finally {
    console.info = origInfo;
    console.warn = origWarn;
    console.error = origError;
  }
}

function makeMemorySql(db, failSelectState) {
  return {
    exec(query, ...args) {
      if (failSelectState && failSelectState() && query.includes("SELECT due, batch FROM scrobble_retry")) {
        throw new Error(`${SYNTH_RAW_ERR} token=${SYNTH_LB_TOKEN} user=${SYNTH_USER}`);
      }
      const rows = db.prepare(query).all(...args);
      return { toArray: () => rows, one: () => rows[0] };
    },
  };
}

async function observeWaitUntil(pending) {
  // Wait long enough for unhandled rejection hooks to fire if no handler was attached.
  await sleep(30);
  const settled = await Promise.allSettled(pending);
  return settled.map((s) => ({
    status: s.status,
    reasonName: s.status === "rejected" ? (s.reason instanceof Error ? s.reason.name : typeof s.reason) : null,
  }));
}

async function signedRequest(keys, customId) {
  const body = JSON.stringify({
    id: SYNTH_PRESS_ID,
    type: 3,
    application_id: SYNTH_APP,
    token: SYNTH_INTERACTION_TOKEN,
    guild_id: SYNTH_GUILD,
    channel: { id: SYNTH_CHANNEL },
    message: { id: SYNTH_MESSAGE },
    member: { user: { id: SYNTH_USER }, roles: [SYNTH_ROLE], permissions: "8" },
    data: { component_type: 2, custom_id: customId },
  });
  const timestamp = String(Math.floor(Date.now() / 1000));
  const signature = await crypto.subtle.sign(
    "Ed25519",
    keys.privateKey,
    new TextEncoder().encode(timestamp + body),
  );
  return new Request("https://music.example/interactions/1", {
    method: "POST",
    body,
    headers: {
      "x-signature-ed25519": hex(signature),
      "x-signature-timestamp": timestamp,
      [REQUEST_ID_HEADER]: SYNTH_REQUEST_ID,
    },
  });
}

async function makeInteractionEnv(keys, overrides = {}) {
  return {
    MUSIC_POOL_SIZE: "1",
    MUSIC_GUILD_ID: SYNTH_GUILD,
    MUSIC_BOT_APP_1: SYNTH_APP,
    MUSIC_BOT_PUBKEY_1: hex(await crypto.subtle.exportKey("raw", keys.publicKey)),
    TWO_MUSIC_LYRICS_ENABLED: "1",
    GUILD_MUSIC: {
      getByName: () => ({
        press: async () => "Paused.",
        lyricView: async () => "success",
        ...(overrides.guild ?? {}),
      }),
    },
    DISCORD_FOLLOWUPS: {
      deliverOutcome: async () => "success",
      editLyricsOutcome: async () => "success",
      ...(overrides.followups ?? {}),
    },
  };
}

const results = { label, nodeVersion: process.version, cases: {} };

// 1. Scrobbler.playingNow success path + cooldown + missing credential
{
  const rec = await captureConsole(async () => {
    const db = new DatabaseSync(":memory:");
    try {
      const sent = [];
      let wakes = 0;
      const scrobbler = new Scrobbler({ sql: makeMemorySql(db) }, { LISTENBRAINZ_TOKEN: SYNTH_LB_TOKEN }, {
        wake: async () => { wakes += 1; },
        count: () => {},
        send: async (req) => {
          sent.push({
            url: req.url,
            method: req.method,
            redirect: req.redirect,
            hasAuth: req.headers.get("authorization") === `Token ${SYNTH_LB_TOKEN}`,
            body: await req.json(),
          });
          return new Response(null, { status: 200 });
        },
      });
      await scrobbler.playingNow(SYNTH_TRACK);
      // Cooldown active (due in future) must skip send cleanly.
      db.prepare("UPDATE scrobble_retry SET due = ? WHERE id = 1").run(Date.now() + 60_000);
      await scrobbler.playingNow(SYNTH_TRACK);
      // Reset due and verify second send works.
      db.prepare("UPDATE scrobble_retry SET due = 0 WHERE id = 1").run();
      await scrobbler.playingNow(SYNTH_TRACK);
      // Missing credential must skip send cleanly.
      const disabled = new Scrobbler({ sql: makeMemorySql(db) }, {}, {
        wake: async () => {},
        count: () => {},
        send: async () => { throw new Error("should not send"); },
      });
      await disabled.playingNow(SYNTH_TRACK);
      return { sentCount: sent.length, firstSent: sent[0], wakes };
    } finally {
      db.close();
    }
  });
  results.cases.scrobbler_success = {
    sentCount: rec.value.sentCount,
    firstUrl: rec.value.firstSent?.url,
    firstListenType: rec.value.firstSent?.body?.listen_type,
    firstHasAuth: rec.value.firstSent?.hasAuth,
    warns: rec.warns,
    unhandledCount: rec.unhandled.length,
    leaks: rec.leaks,
  };
}

// 2. Scrobbler.playingNow wake rejection (via waitUntil observation + subsequent call recovery)
{
  const rec = await captureConsole(async () => {
    const db = new DatabaseSync(":memory:");
    try {
      let failWake = false;
      let sends = 0;
      const scrobbler = new Scrobbler({ sql: makeMemorySql(db) }, { LISTENBRAINZ_TOKEN: SYNTH_LB_TOKEN }, {
        wake: async () => {
          if (failWake) {
            throw new Error(`${SYNTH_RAW_ERR} token=${SYNTH_LB_TOKEN} url=https://api.listenbrainz.org/1/submit-listens user=${SYNTH_USER} track=${SYNTH_TRACK_TITLE}`);
          }
        },
        count: () => {},
        send: async () => {
          sends += 1;
          return new Response(null, { status: 200 });
        },
      });
      await scrobbler.record(newPlay(), SYNTH_TRACK, 10_000, 5_000);
      failWake = true;
      const pending = [scrobbler.playingNow(SYNTH_TRACK)];
      const settled = await observeWaitUntil(pending);
      failWake = false;
      await scrobbler.playingNow(SYNTH_TRACK);
      return { settled, sendsAfterRecovery: sends };
    } finally {
      db.close();
    }
  });
  results.cases.scrobbler_wake_reject = {
    settled: rec.value.settled,
    sendsAfterRecovery: rec.value.sendsAfterRecovery,
    warns: rec.warns,
    unhandledCount: rec.unhandled.length,
    leaks: rec.leaks,
  };
}

// 3. Scrobbler.playingNow SQL #state() failure (tests moving #state() inside try)
{
  const rec = await captureConsole(async () => {
    const db = new DatabaseSync(":memory:");
    try {
      let failState = false;
      let sends = 0;
      const scrobbler = new Scrobbler({ sql: makeMemorySql(db, () => failState) }, { LISTENBRAINZ_TOKEN: SYNTH_LB_TOKEN }, {
        wake: async () => {},
        count: () => {},
        send: async () => {
          sends += 1;
          return new Response(null, { status: 200 });
        },
      });
      failState = true;
      const pending = [scrobbler.playingNow(SYNTH_TRACK)];
      const settled = await observeWaitUntil(pending);
      failState = false;
      await scrobbler.playingNow(SYNTH_TRACK);
      return { settled, sendsAfterRecovery: sends };
    } finally {
      db.close();
    }
  });
  results.cases.scrobbler_state_sql_throw = {
    settled: rec.value.settled,
    sendsAfterRecovery: rec.value.sendsAfterRecovery,
    warns: rec.warns,
    unhandledCount: rec.unhandled.length,
    leaks: rec.leaks,
  };
}

// 4. GuildMusic.reportPlayback (guild.ts:335) waitUntil liveness AND setAlarm rejection
{
  const rec = await captureConsole(async () => {
    const db = new DatabaseSync(":memory:");
    const origFetch = globalThis.fetch;
    try {
      let failAlarm = false;
      let releasePlayingNow;
      let playingNowGate = null;
      const pending = [];
      const ctx = {
        storage: {
          sql: makeMemorySql(db),
          getAlarm: async () => null,
          setAlarm: async () => {
            if (failAlarm) throw new Error(`${SYNTH_RAW_ERR} token=${SYNTH_LB_TOKEN} user=${SYNTH_USER}`);
          },
        },
        id: { equals: (other) => other === SYNTH_GUILD },
        waitUntil: (p) => pending.push(p),
      };
      const env = {
        GUILD_MUSIC: { idFromName: (name) => name },
        MUSIC_GUILD_ID: SYNTH_GUILD,
        MUSIC_POOL_SIZE: "1",
        NNTUNE_API_BASE: "https://nntune.com",
        NNTUNE_API_KEY: "ntk_synthetic",
        LISTENBRAINZ_TOKEN: SYNTH_LB_TOKEN,
      };
      globalThis.fetch = async (req) => {
        if (req instanceof URL) {
          return Response.json({
            mbid: RECORDING_MBID,
            title: SYNTH_TRACK_TITLE,
            artist: "Synthetic Artist",
            release: "Synthetic Album",
            release_mbid: RELEASE_MBID,
            artist_mbid: ARTIST_MBID,
            duration_ms: 60_000,
          });
        }
        if (playingNowGate) await playingNowGate;
        return new Response(null, { status: 200 });
      };

      const guild = new GuildMusic(ctx, env);
      await guild.lease(SYNTH_GUILD, SYNTH_CHANNEL);
      const startedAt = Math.floor(Date.now() / 1000);
      const startReport = { recording_mbid: RECORDING_MBID, play: 1, started_at: startedAt };

      // 4a. Liveness: waitUntil promise must stay pending while playingNow fetch is blocked.
      playingNowGate = new Promise((r) => { releasePlayingNow = r; });
      await guild.reportPlayback(1, 1, startReport);
      let settled = false;
      pending[0].finally(() => { settled = true; });
      const settledImmediately = settled;
      await sleep(25);
      const settledWhileBlocked = settled;
      releasePlayingNow();
      await Promise.all(pending.splice(0));
      const settledAfterRelease = settled;

      // 4b. Rejection: record one play so outbox is non-empty, then fail setAlarm during playingNow.
      playingNowGate = null;
      await guild.reportPlayback(1, 1, { ...startReport, played_ms: 30_000 });
      failAlarm = true;
      await guild.reportPlayback(1, 1, startReport);
      const settledReject = await observeWaitUntil(pending.splice(0));

      return {
        settledImmediately,
        settledWhileBlocked,
        settledAfterRelease,
        settledReject,
      };
    } finally {
      globalThis.fetch = origFetch;
      db.close();
    }
  });
  results.cases.guild_waituntil_playing_now = {
    ...rec.value,
    warns: rec.warns,
    unhandledCount: rec.unhandled.length,
    leaks: rec.leaks,
  };
}

// 5. interactions.ts success paths + waitUntil liveness (lyrics, synced_lyrics, card_reply)
{
  const keys = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]);
  for (const [name, customId] of [
    ["lyrics_success", LYRICS_ID],
    ["synced_lyrics_success", SYNCED_LYRICS_ID],
    ["card_reply_success", PAUSE_ID],
  ]) {
    const rec = await captureConsole(async () => {
      let releaseBg;
      const bgGate = new Promise((r) => { releaseBg = r; });
      const env = await makeInteractionEnv(keys, {
        guild: {
          lyricView: async () => { await bgGate; return "success"; },
          press: async () => { await bgGate; return "Paused."; },
        },
      });
      const pending = [];
      const response = await interaction(
        await signedRequest(keys, customId),
        env,
        { waitUntil: (p) => pending.push(p) },
        SYNTH_REQUEST_ID,
      );
      const body = await response.json();
      let settled = false;
      pending[0].finally(() => { settled = true; });
      const settledImmediately = settled;
      await sleep(25);
      const settledWhileBlocked = settled;
      releaseBg();
      await Promise.all(pending);
      const settledAfterRelease = settled;
      return {
        status: response.status,
        body,
        pendingCount: pending.length,
        settledImmediately,
        settledWhileBlocked,
        settledAfterRelease,
      };
    });
    results.cases[`interactions_${name}`] = {
      ...rec.value,
      infos: rec.infos,
      warns: rec.warns,
      unhandledCount: rec.unhandled.length,
      leaks: rec.leaks,
    };
  }
}

// 6. interactions.ts delivery failure logs music_followup_failed (NOT music_followup_handler_failed)
{
  const keys = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]);
  for (const [name, customId] of [
    ["lyrics_delivery_failure", LYRICS_ID],
    ["card_reply_delivery_failure", PAUSE_ID],
  ]) {
    const rec = await captureConsole(async () => {
      const env = await makeInteractionEnv(keys, {
        guild: {
          lyricView: async () => { throw new Error(`${SYNTH_RAW_ERR} ${SYNTH_WEBHOOK_URL}`); },
          press: async () => "Paused.",
        },
        followups: {
          editLyricsOutcome: async () => { throw new Error(`${SYNTH_RAW_ERR} ${SYNTH_WEBHOOK_URL} ${SYNTH_USER}`); },
          deliverOutcome: async () => { throw new Error(`${SYNTH_RAW_ERR} ${SYNTH_WEBHOOK_URL} ${SYNTH_MSG_TEXT}`); },
        },
      });
      const pending = [];
      const response = await interaction(
        await signedRequest(keys, customId),
        env,
        { waitUntil: (p) => pending.push(p) },
        SYNTH_REQUEST_ID,
      );
      const settled = await observeWaitUntil(pending);
      return { status: response.status, body: await response.json(), settled };
    });
    results.cases[`interactions_${name}`] = {
      ...rec.value,
      infos: rec.infos,
      warns: rec.warns,
      unhandledCount: rec.unhandled.length,
      leaks: rec.leaks,
    };
  }
}

// 7. interactions.ts handler exceptions (Error + non-Error string) for both waitUntil paths
{
  const keys = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]);
  const scenarios = [
    ["lyrics_handler_error", LYRICS_ID, () => { throw new Error(`${SYNTH_RAW_ERR} token=${SYNTH_INTERACTION_TOKEN} url=${SYNTH_WEBHOOK_URL} user=${SYNTH_USER} msg=${SYNTH_MSG_TEXT}`); }],
    ["lyrics_handler_non_error", LYRICS_ID, () => { throw `raw-string token=${SYNTH_INTERACTION_TOKEN} url=${SYNTH_WEBHOOK_URL} user=${SYNTH_USER} msg=${SYNTH_MSG_TEXT}`; }],
    ["card_reply_handler_error", PAUSE_ID, () => { throw new TypeError(`${SYNTH_RAW_ERR} token=${SYNTH_INTERACTION_TOKEN} url=${SYNTH_WEBHOOK_URL} user=${SYNTH_USER} msg=${SYNTH_MSG_TEXT}`); }],
    ["card_reply_handler_non_error", PAUSE_ID, () => { throw `raw-string token=${SYNTH_INTERACTION_TOKEN} url=${SYNTH_WEBHOOK_URL} user=${SYNTH_USER} msg=${SYNTH_MSG_TEXT}`; }],
  ];
  for (const [name, customId, enterSpan] of scenarios) {
    const rec = await captureConsole(async () => {
      const env = await makeInteractionEnv(keys);
      const pending = [];
      const response = await interaction(
        await signedRequest(keys, customId),
        env,
        { waitUntil: (p) => pending.push(p), tracing: { enterSpan } },
        SYNTH_REQUEST_ID,
      );
      const settled = await observeWaitUntil(pending);
      return { status: response.status, body: await response.json(), settled };
    });
    results.cases[`interactions_${name}`] = {
      ...rec.value,
      infos: rec.infos,
      warns: rec.warns,
      unhandledCount: rec.unhandled.length,
      leaks: rec.leaks,
    };
  }
}

console.log(JSON.stringify(results, null, 2));
