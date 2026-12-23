// Discord's gateway and voice server, NNTune, and the container's private host, over real TLS and UDP.
// The kernel delays all but the private host (run.sh). The waits here stand for each service's own work.
import { createDecipheriv, randomBytes } from "node:crypto";
import { createSocket } from "node:dgram";
import { readFileSync } from "node:fs";
import { createServer } from "node:https";
import { createRequire } from "node:module";
import { setTimeout as sleep } from "node:timers/promises";
import { constants, createDeflate } from "node:zlib";

const { WebSocketServer } = createRequire("/repo/wrangler/")("ws");

export const GUILD = "100000000000000001", CHANNEL = "200000000000000001", BOT = "300000000000000001", MEMBER = "400000000000000001";
export const HOSTS = {
  "gateway.discord.gg": "162.159.1.1", "bench.discord.media": "162.159.1.2",
  "api.nntune.com": "162.159.1.4", "stream.nntune.com": "162.159.1.5", "music.internal": "127.0.0.2",
};
const VOICE_UDP = "162.159.1.3";
const SSRC = 7001;

/** Assumed service times in milliseconds. */
export const THINK = {
  identify: 80, join: 30, voiceReady: 10, voiceKey: 10, mls: 40, execute: 5,
  play: 60, range: 60, track: 40, rest: 40, callback: 30, boot: 1500, bootSpread: 300,
};

const tls = { key: readFileSync("/tls/server.key"), cert: readFileSync("/tls/server.pem") };
const listen = (server, host) => new Promise((resolve) => server.listen(443, HOSTS[host], () => resolve(server)));

export const seen = { events: [], packets: [], cards: 0 };
export const reset = () => { seen.events = []; seen.packets = []; seen.cards = 0; };
export const mark = (name, extra) => { seen.events.push({ name, at: performance.now(), ...extra }); };
export const count = (name) => seen.events.filter((event) => event.name === name).length;

const watch = (server, host) => {
  server.on("connection", () => mark(`tcp ${host}`));
  server.on("secureConnection", () => mark(`tls ${host}`));
  return server;
};

/** `loss` closes the gateway after the next READY. It names the answer to the resume: "accept", "expire" or "ignore". */
export const fault = { loss: null, cutVoice: () => {} };
/** When the bot signed in. Discord refuses a sign-in within five seconds of the last one. */
export const signIns = [];

async function gateway() {
  let room = null, onResume, session = [];
  const server = watch(createServer(tls), "gateway.discord.gg");
  new WebSocketServer({ server, perMessageDeflate: false }).on("connection", (socket) => {
    // One zlib stream for the connection, flushed at each message, as `compress=zlib-stream` asks.
    const deflate = createDeflate({ flush: constants.Z_SYNC_FLUSH });
    let tail = Promise.resolve();
    const send = (message) => tail = tail.then(() => new Promise((resolve) => {
      const chunks = [];
      const take = (chunk) => chunks.push(chunk);
      deflate.on("data", take);
      deflate.write(JSON.stringify(message), () => deflate.flush(constants.Z_SYNC_FLUSH, () => {
        deflate.off("data", take);
        socket.send(Buffer.concat(chunks), { binary: true });
        resolve();
      }));
    }));
    const dispatch = (t, d) => {
      const event = { op: 0, s: session.length + 1, t, d };
      session.push(event);
      return send(event);
    };
    socket.on("error", () => {});
    socket.on("message", async (raw) => {
      const { op, d } = JSON.parse(raw);
      if (socket.readyState !== WebSocket.OPEN) return mark(`op ${op} after the close`);
      if (op === 1) return send({ op: 11, d: null });
      if (op === 2) {
        const early = performance.now() - signIns.at(-1) < 4_900; // some slack for the network
        signIns.push(performance.now());
        mark(early ? "identify refused" : "identify");
        if (early) return send({ op: 9, d: false });
        room = null;
        session = [];
        await sleep(THINK.identify);
        dispatch("READY", {
          v: 10, user: { id: BOT, username: "music", discriminator: "0", mfa_enabled: false }, session_id: "gateway-session",
          resume_gateway_url: "wss://gateway.discord.gg", guilds: [], application: { id: BOT, flags: 0 },
        });
        onResume = fault.loss ?? "accept";
        if (!fault.loss) return;
        fault.loss = null;
        await tail;
        await sleep(10);
        mark("gateway closed");
        return socket.close(onResume === "expire" ? 4009 : 4000);
      }
      if (op === 6) {
        mark("gateway resume");
        if (onResume === "ignore") return;
        if (onResume === "expire") return send({ op: 9, d: false });
        session.slice(d.seq).forEach(send);
        return dispatch("RESUMED", {});
      }
      if (op === 4) {
        mark(d.channel_id ? "join" : "leave");
        await sleep(THINK.join);
        dispatch("VOICE_STATE_UPDATE", {
          channel_id: d.channel_id, guild_id: GUILD, user_id: BOT, session_id: "voice-session", deaf: false, mute: false,
          self_deaf: d.self_deaf, self_mute: false, self_video: false, suppress: false, request_to_speak_timestamp: null,
        });
        // Discord names the voice server again only when the bot enters a channel.
        const entered = d.channel_id && d.channel_id !== room;
        room = d.channel_id;
        if (entered) dispatch("VOICE_SERVER_UPDATE", { endpoint: "bench.discord.media:443", guild_id: GUILD, token: "voice-token" });
      }
    });
    send({ op: 10, d: { heartbeat_interval: 41_250 } });
  });
  return listen(server, "gateway.discord.gg");
}

const rotate = (x, n) => (x << n | x >>> 32 - n) >>> 0;
/** The XChaCha20 subkey; Node has the rest of the cipher. */
function hchacha20(key, nonce) {
  const s = Uint32Array.of(0x61707865, 0x3320646e, 0x79622d32, 0x6b206574,
    ...[0, 4, 8, 12, 16, 20, 24, 28].map((at) => key.readUInt32LE(at)), ...[0, 4, 8, 12].map((at) => nonce.readUInt32LE(at)));
  const quarter = (a, b, c, d) => {
    s[a] += s[b]; s[d] = rotate(s[d] ^ s[a], 16); s[c] += s[d]; s[b] = rotate(s[b] ^ s[c], 12);
    s[a] += s[b]; s[d] = rotate(s[d] ^ s[a], 8); s[c] += s[d]; s[b] = rotate(s[b] ^ s[c], 7);
  };
  for (let round = 0; round < 10; round++) {
    quarter(0, 4, 8, 12); quarter(1, 5, 9, 13); quarter(2, 6, 10, 14); quarter(3, 7, 11, 15);
    quarter(0, 5, 10, 15); quarter(1, 6, 11, 12); quarter(2, 7, 8, 13); quarter(3, 4, 9, 14);
  }
  const out = Buffer.alloc(32);
  [0, 1, 2, 3, 12, 13, 14, 15].forEach((word, at) => out.writeUInt32LE(s[word], at * 4));
  return out;
}

/** Throws unless the seal is valid. */
export function decryptOpus(key, datagram) {
  const nonce = Buffer.alloc(24);
  datagram.copy(nonce, 0, datagram.length - 4);
  const cipher = createDecipheriv("chacha20-poly1305", hchacha20(key, nonce.subarray(0, 16)),
    Buffer.concat([Buffer.alloc(4), nonce.subarray(16)]), { authTagLength: 16 });
  cipher.setAAD(datagram.subarray(0, 12), { plaintextLength: datagram.length - 32 });
  cipher.setAuthTag(datagram.subarray(-20, -4));
  const body = Buffer.concat([cipher.update(datagram.subarray(12, -20)), cipher.final()]);
  return body.subarray(0, -1); // the DAVE stand-in's trailer
}

async function voice() {
  let key;
  const udp = createSocket("udp4");
  udp.on("message", (datagram, from) => {
    const at = performance.now();
    if (datagram.length === 74 && datagram.readUInt16BE(0) === 1) {
      const reply = Buffer.alloc(74);
      reply.writeUInt16BE(2, 0); reply.writeUInt16BE(70, 2); reply.writeUInt32BE(SSRC, 4);
      reply.write(from.address, 8); reply.writeUInt16BE(from.port, 72);
      mark("discovery");
      udp.send(reply, from.port, from.address);
    } else if (datagram.length > 32 && datagram[0] === 0x80 && datagram[1] === 120) {
      seen.packets.push({ at, sequence: datagram.readUInt16BE(2), timestamp: datagram.readUInt32BE(4), key, datagram });
    }
  });
  await new Promise((resolve) => udp.bind(50_000, VOICE_UDP, resolve));

  const server = watch(createServer(tls), "bench.discord.media");
  new WebSocketServer({ server, perMessageDeflate: false }).on("connection", (socket) => {
    let seq = 0;
    fault.cutVoice = () => { mark("voice closed"); socket.close(4015); };
    const send = (op, d) => socket.send(JSON.stringify({ op, d }));
    const binary = (op, ...bytes) => socket.send(Buffer.from([0, ++seq, op, ...bytes]));
    socket.on("error", () => {});
    socket.on("message", async (raw, isBinary) => {
      if (isBinary) {
        if (raw[0] !== 26) return;
        // A listener in the room adds the bot to the encrypted group and welcomes it.
        await sleep(THINK.mls);
        return binary(30, 0, 1, 1);
      }
      const { op, d } = JSON.parse(raw);
      if (op === 0) {
        await sleep(THINK.voiceReady);
        send(2, { ip: VOICE_UDP, port: 50_000, ssrc: SSRC, modes: ["aead_xchacha20_poly1305_rtpsize"] });
      } else if (op === 1) {
        key = randomBytes(32);
        await sleep(THINK.voiceKey);
        send(4, { mode: "aead_xchacha20_poly1305_rtpsize", secret_key: [...key], dave_protocol_version: 1 });
        send(11, { user_ids: [MEMBER] });
        binary(25, 4);
      } else if (op === 3) {
        send(6, { t: d.t });
      } else if (op === 7) {
        mark("voice resume");
        send(9, null);
      } else if (op === 23) {
        await sleep(THINK.execute);
        send(22, { transition_id: d.transition_id });
      }
    });
    send(8, { heartbeat_interval: 13_750 });
  });
  return listen(server, "bench.discord.media");
}

const songs = new Map();
export function addSong(mbid, file, ms) { songs.set(mbid, { bytes: readFileSync(file), ms }); }
export const song = (mbid) => {
  const { ms } = songs.get(mbid);
  return { mbid, title: "Synthetic song", artist: "Bench", release: "Bench", duration_ms: ms, art_url: null };
};

/** The play grants are a service account's: a fixed 15-minute lease and no heartbeat. */
async function nntune() {
  const json = (response, body, status = 200) => {
    const bytes = JSON.stringify(body);
    response.writeHead(status, { "content-type": "application/json", "content-length": Buffer.byteLength(bytes) }).end(bytes);
  };
  // Cloudflare keeps an idle client connection for 400 s.
  const options = { ...tls, keepAliveTimeout: 400_000, requestTimeout: 0 };
  let plays = 0;
  const api = watch(createServer(options, async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk;
    if (request.url === "/v1/plays") {
      const { track_id } = JSON.parse(body);
      mark("play");
      await sleep(THINK.play);
      const now = Math.floor(Date.now() / 1000);
      return json(response, {
        grant: "grant", play_id: `play-${++plays}`, lease_epoch: 1, expires_at: now + 900, lease_expires_at: now + 890,
        heartbeat_interval_secs: null, stream_url: `https://stream.nntune.com/play/${track_id}`,
      });
    }
    const track = request.url.match(/^\/v1\/tracks\/(.+)$/);
    if (!track) return json(response, {}, 404);
    await sleep(THINK.track);
    json(response, song(track[1]));
  }), "api.nntune.com");
  const stream = watch(createServer(options, async (request, response) => {
    const { bytes } = songs.get(request.url.split("/")[2]);
    const [, from, to] = request.headers.range.match(/^bytes=(\d+)-(\d+)$/).map(Number);
    const last = Math.min(to, bytes.length - 1);
    mark("range", { from });
    await sleep(THINK.range);
    response.writeHead(206, { "content-type": "audio/flac", "content-length": last - from + 1, "content-range": `bytes ${from}-${last}/${bytes.length}` });
    response.end(bytes.subarray(from, last + 1));
  }), "stream.nntune.com");
  return Promise.all([listen(api, "api.nntune.com"), listen(stream, "stream.nntune.com")]);
}

/** Requests the container proxy would intercept go to the Worker's own handler. */
async function internal(handler) {
  const server = createServer({ ...tls, keepAliveTimeout: 400_000 }, async (incoming, outgoing) => {
    const chunks = [];
    for await (const chunk of incoming) chunks.push(chunk);
    const headers = Object.entries(incoming.headers).filter(([, value]) => typeof value === "string");
    const response = await handler(new Request(`https://music.internal${incoming.url}`, { method: incoming.method, headers, body: Buffer.concat(chunks) }));
    const body = Buffer.from(await response.arrayBuffer());
    outgoing.writeHead(response.status, Object.fromEntries(response.headers)).end(body);
  });
  return listen(server, "music.internal");
}

export const start = (handler) => Promise.all([gateway(), voice(), nntune(), internal(handler)]);
