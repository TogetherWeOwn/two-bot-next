// The music Worker's real code, with the real container SDK, on a stand-in for the Workers runtime.
// Discord and NNTune answer after one round trip and their assumed service time, two-bot after its service time.
import { createHash, createHmac, randomBytes } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as sleep } from "node:timers/promises";
import { forwardControl } from "/repo/wrangler/src/music-bridge.ts";
import { MusicBot } from "/repo/wrangler/src/music/bot.ts";
import { GuildMusic } from "/repo/wrangler/src/music/guild.ts";
import { MusicControl } from "/repo/wrangler/src/music/index.ts";
import { BOT, CHANNEL, GUILD, MEMBER, THINK, mark, seen, song } from "./services.mjs";

const loopback = globalThis.fetch;
const HMAC = randomBytes(32);
export const state = { memberChannel: CHANNEL, voiceStatus: 200, rtt: 0, env: undefined };

globalThis.fetch = async (input, init) => {
  const url = new URL(input instanceof Request ? input.url : input);
  if (url.hostname === "127.0.0.1") return loopback(input, init);
  const answer = async (ms, body, status = 200) => {
    await sleep(state.rtt + ms);
    return new Response(status === 200 ? JSON.stringify(body) : null, { status });
  };
  if (url.hostname === "api.nntune.com") return answer(THINK.track, song(url.pathname.split("/").at(-1)));
  if (url.pathname === `/api/v10/guilds/${GUILD}/voice-states/${MEMBER}`) {
    mark("member check");
    return answer(THINK.rest, { user_id: MEMBER, channel_id: state.memberChannel }, state.voiceStatus);
  }
  if (url.pathname.startsWith(`/api/v10/channels/${CHANNEL}/messages`)) {
    seen.cards++;
    const { components } = JSON.parse(init.body);
    return answer(THINK.rest, { id: "500000000000000001", channel_id: CHANNEL, author: { id: BOT }, components });
  }
  throw Error(`unexpected request ${url.href}`);
};

function storage() {
  const db = new DatabaseSync(":memory:");
  const values = new Map();
  const sql = { exec: (query, ...args) => {
    const rows = db.prepare(query).all(...args);
    return { toArray: () => rows, one: () => rows[0], [Symbol.iterator]: () => rows[Symbol.iterator]() };
  } };
  return {
    sql, transactionSync: (run) => run(), getAlarm: async () => null, setAlarm: async () => {}, deleteAlarm: async () => {}, sync: async () => {},
    kv: { get: (key) => values.get(key), put: (key, value) => { values.set(key, value); } },
    get: async (key) => values.get(key), delete: async (key) => values.delete(key),
    put: async (key, value) => { for (const [k, v] of typeof key === "string" ? [[key, value]] : Object.entries(key)) values.set(k, v); },
  };
}
const context = (name, extra) => ({
  storage: storage(), id: { name, equals: (other) => other.name === name, toString: () => name },
  waitUntil: () => {}, blockConcurrencyWhile: (run) => run(), exports: { ContainerProxy: () => ({}) }, ...extra,
});

export function worker(launch) {
  let guild, bot;
  const env = state.env = {
    MUSIC_GUILD_ID: GUILD, MUSIC_CONTROL_HMAC: HMAC.toString("hex"), MUSIC_POOL_SIZE: "1", MUSIC_BOT_TOKEN_1: "token", MUSIC_BOT_APP_1: BOT,
    NNTUNE_API_BASE: "https://api.nntune.com", NNTUNE_STREAM_ORIGIN: "https://stream.nntune.com", NNTUNE_API_KEY: "ntk_bench",
    TWO_BOT: { fetch: async (request) => {
      await sleep(THINK.callback);
      const route = new URL(request.url).pathname.split("/").at(-1);
      return Response.json({ command: { music: "600000000000000001" }, "humans-present": { presence: "occupied" }, requesters: [] }[route] ?? {});
    } },
    GUILD_MUSIC: { idFromName: (name) => ({ name }), getByName: () => guild },
    MUSIC_BOT: { getByName: () => bot, idFromString: (name) => ({ name }), get: () => bot },
  };
  let kill, exited;
  const container = {
    running: false,
    start({ env: vars }) {
      container.running = true;
      const booted = sleep(state.boot);
      exited = booted.then(() => { mark("container up"); return launch(vars); }).then((player) => { kill = player.kill; return player.exited; });
      exited.then(() => { container.running = false; });
    },
    monitor: () => exited, destroy: async () => { await kill?.(); await exited; }, signal: () => kill?.(),
    interceptOutboundHttp: async () => {}, interceptOutboundHttps: async () => {}, interceptAllOutboundHttp: async () => {}, setInactivityTimeout: async () => {},
    getTcpPort: () => ({ fetch: async (url, init) => {
      const { pathname } = new URL(url);
      if (pathname === "/control") mark("control");
      return loopback(`http://127.0.0.1:8080${pathname}`, init)
        .catch((error) => { throw error.name === "AbortError" ? error : Error("the container is not listening in the TCP address 10.0.0.1:8080"); });
    } }),
  };
  bot = new MusicBot(context("bot", { container }), env);
  guild = new GuildMusic(context(GUILD), env);
  const control = new MusicControl({}, env);

  const send = (target, seconds, fields) => {
    const now = Date.now(), time = Math.floor(now / 1000), nonce = randomBytes(16);
    const body = JSON.stringify({ guild_id: GUILD, channel_id: CHANNEL, member_id: MEMBER, expires_at_ms: now + seconds * 1_000, ...fields });
    const long = (value) => { const bytes = Buffer.alloc(8); bytes.writeBigUInt64BE(BigInt(value)); return bytes; };
    const signature = createHmac("sha256", HMAC).update(Buffer.concat([Buffer.from("two-music-control-v1\x01"), long(4), Buffer.from("POST"),
      long(target.length), Buffer.from(target), createHash("sha256").update(body).digest(), long(time), nonce])).digest("hex");
    return forwardControl(new Request(`https://two-music.internal${target}`, { method: "POST", body, headers: {
      "x-music-timestamp": String(time), "x-music-nonce": nonce.toString("hex"), "x-music-signature": signature } }), control, "https://two-music.internal");
  };
  const play = (recording_mbid) => send("/internal/session/play", 45, { recording_mbid, play_next: false, live: false, requested_at_ms: Date.now() });
  const stop = () => send("/internal/session/control", 8, { action: "stop" });
  return { play, stop, close: () => container.running && container.destroy() };
}
export const internal = (request) => MusicBot.outboundByHost["music.internal"](request, state.env, { containerId: "bot" });
