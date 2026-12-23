// Request to first playable audio frame, for two players taking turns on the same stage.
// usage: bench.mjs <scenario> <rounds> <round trip ms,...> <player> [<player>]   (one JSON line per sample)
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { setTimeout as sleep } from "node:timers/promises";
import { addSong, CHANNEL, count, decryptOpus, mark, reset, seen, start, THINK } from "./services.mjs";
import { internal, state, worker } from "./worker.mjs";

const [scenario, rounds, rtts, ...players] = process.argv.slice(2);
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

async function locked(run, options = []) {
  const holder = spawn("flock", [...options, "/timing.lock", "sh", "-c", "echo held; cat"], { stdio: ["pipe", "pipe", "inherit"] });
  const held = await new Promise((resolve) => { holder.stdout.once("data", () => resolve(true)); holder.once("exit", () => resolve(false)); });
  try { return await run(held); } finally { holder.stdin.end(); }
}

const logs = [];
function launch(name) {
  return (env) => {
    const exited = fetch("http://127.0.0.1:9000/start", { method: "POST", body: JSON.stringify({ name, env }) })
      .then((response) => response.json()).then((result) => { logs.push(result); return result.code; });
    return { exited, stop: () => fetch("http://127.0.0.1:9000/stop", { method: "POST" }) };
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

/** Every time is in ms after the request. */
async function ask(room, mbid) {
  reset();
  const asked = performance.now();
  const answer = room.play(mbid).then((response) => ({ status: response.status, answered: performance.now() - asked }));
  await until(() => seen.packets.length && seen.packets.some(audible), 40_000, "audio");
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
  return worker(launch(player));
}
const quiet = () => until(() => performance.now() - seen.packets.at(-1).at > 1_000, 90_000, "end of the song");

const scenarios = {
  async cold(player, emit) {
    const room = await fresh(player);
    emit(await ask(room, LONG));
    await room.close();
  },
  async warm(player, emit) {
    const room = await fresh(player);
    await ask(room, SHORT);
    for (let song = 0; song < 5; song++) {
      await quiet();
      await sleep(Math.random() * 1_000);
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
    // Waiting longer for the lock could pass 350 s, where the new player lets go as well.
    await locked(async (held) => {
      const idle = Math.round(performance.now() - seen.packets.at(-1).at);
      emit({ idle, locked: held, ...await ask(room, SHORT) });
    }, ["-w", "150"]);
    await room.close();
  },
  async refused(player, emit) {
    for (const [reason, change, expected] of [
      ["elsewhere", { memberChannel: "200000000000000002" }, 403], ["not in voice", { voiceStatus: 404 }, 403], ["check failed", { voiceStatus: 500 }, 503],
    ]) {
      const room = await fresh(player);
      const refuse = async (when) => {
        reset();
        Object.assign(state, change);
        const { status } = await room.play(SHORT);
        await sleep(3_000);
        Object.assign(state, { memberChannel: CHANNEL, voiceStatus: 200 });
        const effects = { joins: count("join"), plays: count("play"), packets: seen.packets.length };
        emit({ reason, when, status, ...effects, ok: status === expected && Object.values(effects).every((n) => n === 0) });
      };
      await refuse("cold");
      emit({ reason, when: "allowed after", ok: (await ask(room, SHORT)).status === 204 });
      await quiet();
      await refuse("warm");
      await room.close();
    }
  },
  async song(player, emit) {
    const room = await fresh(player);
    const { ms } = await ask(room, LONG);
    await quiet();
    const packets = seen.packets.map((packet) => ({ ...packet, opus: opus(packet) }));
    const gaps = packets.slice(1).map(({ at }, i) => at - packets[i].at).sort((a, b) => a - b);
    const hash = createHash("sha256");
    for (const { opus: bytes } of packets) hash.update(Buffer.of(bytes.length >> 8, bytes.length & 255)).update(bytes);
    const step = (field, by, size) => packets.slice(1).every((packet, i) => packet[field] === (packets[i][field] + by) % size);
    emit({ ms, packets: packets.length, bytes: packets.reduce((sum, { opus: bytes }) => sum + bytes.length, 0), sha256: hash.digest("hex"),
      inOrder: step("sequence", 1, 2 ** 16) && step("timestamp", 960, 2 ** 32),
      gap: { p50: gaps[gaps.length >> 1], p99: gaps[Math.floor(gaps.length * 0.99)], max: gaps.at(-1) },
      gapsOver40: gaps.filter((gap) => gap > 40).length, gapsOver100: gaps.filter((gap) => gap > 100).length });
    await room.close();
  },
};

await start(internal);
for (const rtt of rtts.split(",").map(Number)) {
  network(rtt);
  const block = async () => {
    for (let round = 0; round < Number(rounds); round++) {
      // The Worker looks for the container every 300 ms. Each round gives both players the same place in that wait.
      state.boot = THINK.boot + ((round + 0.5) / Number(rounds) - 0.5) * THINK.bootSpread;
      for (const player of round % 2 ? players.toReversed() : players) {
        await scenarios[scenario](player, (sample) => console.log(JSON.stringify({ scenario, player, rtt, round, ...sample })));
      }
    }
  };
  // A refusal is counted, not timed, and an idle player only needs the lock once its wait is over.
  await (["refused", "idle"].includes(scenario) ? block() : locked(block));
}
process.exit();
