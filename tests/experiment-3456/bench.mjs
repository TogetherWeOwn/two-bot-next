// Request to first playable audio frame, for players taking turns on the same stage.
// usage: bench.mjs <scenario> <rounds>[:<first>-<last>] <round trip ms,...> <player> ...   (one JSON line per sample)
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { loadavg } from "node:os";
import { setTimeout as sleep } from "node:timers/promises";
import { orders } from "./orders.mjs";
import { addSong, CHANNEL, count, decryptOpus, fault, mark, reset, seen, signIns, start, THINK } from "./services.mjs";
import { internal, state, worker } from "./worker.mjs";

const [scenario, span, rtts, ...players] = process.argv.slice(2);
const [rounds, first = 0, last = rounds - 1] = span.split(/[:-]/).map(Number);
const SHORT = "10000000-0000-4000-8000-000000000001", LONG = "10000000-0000-4000-8000-000000000002";
const SILENCE = "f8fffe";
addSong(SHORT, "/audio/short.flac", 2_000);
addSong(LONG, "/audio/long.flac", 60_000);

/** Half the round trip each way. The song's download has a path of its own, so it holds nothing else up. */
const network = (rtt) => {
  state.rtt = rtt;
  const delay = ["netem", "limit", "100000", "delay", `${rtt / 2}ms`];
  execFileSync("tc", ["qdisc", "replace", "dev", "lo", "parent", "1:3", "handle", "30:", ...delay]);
  execFileSync("tc", ["qdisc", "replace", "dev", "lo", "parent", "1:4", "handle", "40:", ...delay, "rate", "50mbit"]);
};

/** Idle players wait side by side and are timed one after another. */
async function alone(run) {
  const holder = spawn("flock", ["/turn.lock", "sh", "-c", "echo held; cat"], { stdio: ["pipe", "pipe", "inherit"] });
  await new Promise((resolve) => holder.stdout.once("data", resolve));
  try { return await run(); } finally { holder.stdin.end(); }
}

const logs = [];
function launch(name) {
  return (env) => {
    const exited = fetch("http://127.0.0.1:9000/start", { method: "POST", body: JSON.stringify({ name, env }) })
      .then((response) => response.json()).then((result) => { logs.push({ ...result, at: performance.now() }); return result.code; });
    return { exited, kill: () => fetch("http://127.0.0.1:9000/stop", { method: "POST" }) };
  };
}

const opus = ({ key, datagram }) => decryptOpus(key, datagram);
const audible = (packet) => opus(packet).toString("hex") !== SILENCE;
async function until(done, ms, what) {
  for (const deadline = performance.now() + ms; !done();) {
    if (performance.now() > deadline) throw Error(`no ${what} within ${ms} ms: ${JSON.stringify({ events: seen.events.map(({ name }) => name), logs: logs.at(-1) })}`);
    await sleep(5);
  }
}

/** The audio of one song: its bytes, its order, and how evenly it arrives. */
function listen() {
  const packets = seen.packets.map((packet) => ({ ...packet, opus: opus(packet) }));
  const gaps = packets.slice(1).map(({ at }, i) => at - packets[i].at).sort((a, b) => a - b);
  const hash = createHash("sha256");
  for (const { opus: bytes } of packets) hash.update(Buffer.of(bytes.length >> 8, bytes.length & 255)).update(bytes);
  const step = (field, by, size) => packets.slice(1).every((packet, i) => packet[field] === (packets[i][field] + by) % size);
  return { packets: packets.length, bytes: packets.reduce((sum, { opus: bytes }) => sum + bytes.length, 0), sha256: hash.digest("hex"),
    inOrder: step("sequence", 1, 2 ** 16) && step("timestamp", 960, 2 ** 32),
    gap: { p50: gaps[gaps.length >> 1], p99: gaps[Math.floor(gaps.length * 0.99)], max: gaps.at(-1) },
    gapsOver40: gaps.filter((gap) => gap > 40).length, gapsOver100: gaps.filter((gap) => gap > 100).length };
}

/** Every time is in ms after the request. */
async function ask(room, mbid, patience = 40_000) {
  reset();
  const asked = performance.now();
  const answer = room.play(mbid).then((response) => ({ status: response.status, answered: performance.now() - asked }));
  await until(() => seen.packets.length && seen.packets.some(audible), patience, "audio");
  const first = seen.packets.find(audible).at - asked;
  const steps = {};
  for (const { name, at } of seen.events) steps[name] ??= Math.round(at - asked);
  const handshakes = Object.fromEntries(seen.events.filter(({ name }) => name.startsWith("tls ")).map(({ name }) => [name.slice(4), count(name)]));
  if (!(steps.control < first)) throw Error(`audio before the player's command: ${JSON.stringify(steps)}`);
  return { ms: first, ...await answer, handshakes, steps };
}

async function fresh(player) {
  // Packets of the last player may still be on their way.
  await sleep(500);
  signIns.length = 0;
  return worker(launch(player));
}
/** The sign-ins so far, and the shortest time between two of them. */
const signedIn = () => ({ signIns: signIns.length, signInGap: signIns.length > 1 ? Math.min(...signIns.slice(1).map((at, i) => at - signIns[i])) : undefined });
/** How the player says its transport ended. */
const outcome = () => logs.at(-1)?.log.match(/transport ended.*?(Ok|Err)\W*(\w+)/)?.slice(1).join(" ");
const quiet = () => until(() => performance.now() - seen.packets.at(-1).at > 1_000, 90_000, "end of the song");

const scenarios = {
  async cold(player, emit) {
    const room = await fresh(player);
    emit(await ask(room, LONG));
    await room.close();
  },
  async warm(player, emit, round) {
    const room = await fresh(player);
    await ask(room, SHORT);
    for (let song = 0; song < 5; song++) {
      await quiet();
      await sleep(((round * 5 + song) * 0.37 % 1) * 1_000); // any moment of the player's clock, and the same for every player
      const idle = Math.round(performance.now() - seen.packets.at(-1).at);
      emit({ idle, ...await ask(room, SHORT) });
    }
    await room.close();
  },
  /** 95 s without a request to NNTune is past reqwest's default 90 s for an idle connection. */
  async idle(player, emit) {
    const room = await fresh(player);
    await ask(room, SHORT);
    await quiet();
    await sleep(94_000);
    await alone(async () => {
      const idle = Math.round(performance.now() - seen.packets.at(-1).at);
      emit({ idle, ...await ask(room, SHORT) });
    });
    await room.close();
  },
  async refused(player, emit) {
    for (const [reason, change, expected] of [
      ["elsewhere", ELSEWHERE, 403], ["not in voice", { voiceStatus: 404 }, 403], ["check failed", { voiceStatus: 500 }, 503],
    ]) {
      const room = await fresh(player);
      await refuse(room, "cold", reason, change, expected, emit);
      emit({ reason, when: "allowed after", ok: (await ask(room, SHORT)).status === 204 });
      await quiet();
      await refuse(room, "warm", reason, change, expected, emit);
      await room.close();
    }
  },
  async song(player, emit) {
    const room = await fresh(player);
    const { ms } = await ask(room, LONG);
    await quiet();
    emit({ ms, ...listen() });
    await room.close();
  },
  async recovery(player, emit) {
    // The first request is refused, so a player that signs in early has a sign-in to keep, to give up after 10 s, or to lose.
    // A player that does not sign in early gets the same requests at the same times, and has nothing to lose.
    const losses = [["sign-in kept"], ["connection lost", "accept"], ["session expired", "expire"], ["resume unanswered", "ignore"]];
    for (const [name, seconds, loss] of [
      ...[1, 3, 5].flatMap((seconds) => losses.map(([name, loss]) => [name, seconds, loss])), ["sign-in unused for 10 s", 12],
    ]) {
      const room = await fresh(player);
      fault.loss = loss ?? null;
      let refusal;
      await refuse(room, "cold", "elsewhere", ELSEWHERE, 403, (result) => { refusal = result; }, seconds);
      fault.loss = null;
      const answer = await ask(room, SHORT);
      await quiet();
      const { gap, ...audio } = listen();
      emit({ fault: `${name}, ${seconds} s after a refusal`, refusal, ...answer, ...signedIn(), joins: count("join"), plays: count("play"), ...audio });
      await room.close();
    }
  },
  /** The voice connection closes during the second song. */
  async cut(player, emit) {
    const room = await fresh(player);
    await ask(room, SHORT);
    await quiet();
    const whole = listen();
    await ask(room, SHORT);
    await sleep(500);
    fault.cutVoice();
    await quiet();
    const { gap, ...cut } = listen();
    emit({ fault: "voice closed during a song", resumes: count("voice resume"), pause: gap.max, sameAudio: cut.sha256 === whole.sha256, ...cut });
    await room.close();
  },
  /** The gateway closes between sign-in and join (#3521). The player's own error comes from its log. */
  async dropped(player, emit) {
    const room = await fresh(player);
    fault.loss = "accept";
    const asked = performance.now(), ended = logs.length;
    const answer = await ask(room, SHORT, 16_000).catch(() => null);
    const effects = { status: answer?.status, joins: count("join"), joinsLost: count("op 4 after the close"), plays: count("play"), packets: seen.packets.length, resumes: count("gateway resume"), ...signedIn() };
    const joined = seen.events.find(({ name }) => name === "gateway closed")?.at - asked;
    const exit = logs.length > ended ? { outcome: outcome(), ended: logs.at(-1).at - asked } : {};
    fault.loss = null;
    emit({ fault: "gateway closed between sign-in and join", played: Boolean(answer), audio: answer?.ms, closed: joined, ...effects, ...exit });
    await room.close();
  },
  /** A member stops the song at once, or after 0.5 s while a player whose session expired waits to sign in again. */
  async stopped(player, emit) {
    for (const [name, seconds, loss, wait] of [
      ["stopped at once, 3 s after a refusal", 3, null, 0], ["stopped at once, 12 s after a refusal", 12, null, 0],
      ["session expired, stopped after 0.5 s", 3, "expire", 500],
    ]) {
      const room = await fresh(player);
      fault.loss = loss;
      await refuse(room, "cold", "elsewhere", ELSEWHERE, 403, () => {}, seconds);
      fault.loss = null;
      reset();
      const { status } = await room.play(SHORT);
      await sleep(wait);
      const at = performance.now(), stop = await room.stop();
      await sleep(8_000);
      const later = (name) => seen.events.filter((event) => event.name === name && event.at > at).length;
      emit({ fault: name, status, stop: stop.status, joinsBefore: count("join") - later("join"), joinsAfter: later("join"), audible: seen.packets.filter(audible).length, ...signedIn() });
      await room.close();
    }
  },
};

const ELSEWHERE = { memberChannel: "200000000000000002" };
/** A refused request must not join, start a play or send audio. */
async function refuse(room, when, reason, change, expected, emit, seconds = 3) {
  reset();
  Object.assign(state, change);
  const { status } = await room.play(SHORT);
  await sleep(seconds * 1_000);
  Object.assign(state, { memberChannel: CHANNEL, voiceStatus: 200 });
  const effects = { joins: count("join"), plays: count("play"), packets: seen.packets.length };
  const early = { signIns: count("identify"), closed: count("gateway closed") };
  emit({ reason, when, status, ...effects, ...early, ok: status === expected && Object.values(effects).every((n) => n === 0) });
}

await start(internal);
for (const rtt of rtts.split(",").map(Number)) {
  network(rtt);
  for (let round = first; round <= last; round++) {
    // The Worker looks for the container every 300 ms. Each round gives every player the same place in that wait.
    state.boot = THINK.boot + ((round + 0.5) / rounds - 0.5) * THINK.bootSpread;
    const turns = orders(players), order = turns[round % turns.length];
    for (const [turn, player] of order.entries()) {
      await scenarios[scenario](player, (sample) => console.log(JSON.stringify({ scenario, player, rtt, round, turn,
        at: new Date().toISOString(), lock: process.env.HELD || null, load: Math.round(loadavg()[0]), ...sample })), round);
    }
  }
}
process.exit();
