// Summarize bench.mjs output. usage: report.mjs <file.jsonl> ...
import { readFileSync } from "node:fs";

const samples = process.argv.slice(2).flatMap((file) => readFileSync(file, "utf8").split("\n").filter((line) => line.startsWith("{")).map((line) => JSON.parse(line)));
const quantile = (sorted, q) => {
  const at = (sorted.length - 1) * q, low = Math.floor(at);
  return sorted[low] + (sorted[Math.ceil(at)] - sorted[low]) * (at - low);
};
const spread = (values) => {
  const sorted = values.toSorted((a, b) => a - b);
  return { n: sorted.length, median: quantile(sorted, 0.5), low: sorted[0], high: sorted.at(-1), p25: quantile(sorted, 0.25), p75: quantile(sorted, 0.75) };
};
const timed = samples.filter(({ ms, steps }) => ms && steps);
const groups = Map.groupBy(timed, ({ scenario, fault, rtt }) => [fault ?? scenario, rtt].join("|"));
const order = [...new Set(samples.filter(({ scenario }) => scenario).map(({ player }) => player))];
const ms = (value) => value.toFixed(0).padStart(6);

for (const [name, rows] of groups) {
  const [scenario, rtt] = name.split("|");
  console.log(`${scenario}, round trip ${rtt} ms\n  player      n  median    p25    p75    min    max   control>audio  handshakes  locked`);
  const of = new Map(order.map((player) => [player, rows.filter((row) => row.player === player)]));
  for (const [player, mine] of of) {
    if (!mine.length) continue;
    const total = spread(mine.map((row) => row.ms)), inside = spread(mine.map((row) => row.ms - row.steps.control));
    const handshakes = mine.reduce((sum, row) => sum + Object.values(row.handshakes).reduce((a, b) => a + b, 0), 0) / mine.length;
    const locks = "lock" in mine[0] ? `${mine.filter(({ lock }) => lock).length}/${mine.length}` : "not recorded";
    console.log(`  ${player.padEnd(9)} ${String(total.n).padStart(3)}  ${[total.median, total.p25, total.p75, total.low, total.high].map(ms).join(" ")}  ${ms(inside.median)}         ${handshakes.toFixed(1)}         ${locks}`);
  }
  // The nth sample of one player belongs with the nth of the other: the same round, and the same song in it.
  for (const [i, one] of order.entries()) for (const other of order.slice(i + 1)) {
    const [before, after] = [of.get(one), of.get(other)];
    if (!before.length || before.length !== after.length) continue;
    const saved = before.map((row, n) => row.ms - after[n].ms), { median, low, high } = spread(saved);
    console.log(`    ${one} to ${other}: ${(spread(before.map((row) => row.ms)).median / spread(after.map((row) => row.ms)).median).toFixed(2)}x. Saved per pair: median ${median.toFixed(0)}, ${low.toFixed(0)} to ${high.toFixed(0)} ms, faster in ${saved.filter((value) => value > 0).length} of ${saved.length}`);
  }
}

// Milliseconds added per millisecond of round trip: how many round trips the start waits for, one after another.
for (const scenario of new Set(samples.map((row) => row.scenario))) for (const player of order) {
  const points = samples.filter((row) => row.scenario === scenario && row.player === player && row.ms && row.steps);
  if (new Set(points.map(({ rtt }) => rtt)).size < 2) continue;
  const mean = (values) => values.reduce((a, b) => a + b, 0) / values.length;
  const slope = (value) => {
    const x = mean(points.map(({ rtt }) => rtt)), y = mean(points.map(value));
    return points.reduce((sum, row) => sum + (row.rtt - x) * (value(row) - y), 0) / points.reduce((sum, row) => sum + (row.rtt - x) ** 2, 0);
  };
  console.log(`${scenario} ${player}: ${slope((row) => row.ms).toFixed(1)} round trips from the request, ${slope((row) => row.ms - row.steps.control).toFixed(1)} from the player's command`);
}

const tally = (rows, ok) => `${rows.filter(ok).length} of ${rows.length}`;
const only = (values) => [...new Set(values)].join(" or ");
for (const player of samples.some(({ scenario }) => scenario === "refused") ? order : []) {
  const rows = samples.filter((row) => row.scenario === "refused" && row.player === player);
  console.log(`${player}: ${tally(rows.filter(({ status }) => status), ({ ok }) => ok)} refusals cause no join, play or audio, ${tally(rows.filter(({ status }) => !status), ({ ok }) => ok)} allowed follow-ups play`);
}
for (const rows of Map.groupBy(samples.filter(({ refusal }) => refusal), ({ fault, player }) => `${fault}|${player}`).values()) {
  const [{ fault, player }] = rows;
  const gaps = rows.map(({ signInGap }) => signInGap).filter(Boolean);
  console.log(`${fault}, ${player}: refused quietly ${tally(rows, ({ refusal }) => refusal.ok)}, signed in before the allowed request ${tally(rows, ({ refusal }) => refusal.signIns)}, lost that connection ${tally(rows, ({ refusal }) => refusal.closed)}, one join and one play ${tally(rows, ({ joins, plays }) => joins === 1 && plays === 1)}, in order ${tally(rows, ({ inOrder }) => inOrder)}, sha256 ${only(rows.map(({ sha256 }) => sha256.slice(0, 16)))}, sign-ins ${only(rows.map(({ signIns }) => signIns))}${gaps.length ? `, at least ${(Math.min(...gaps) / 1_000).toFixed(2)} s apart` : ""}`);
}
for (const { player, rtt, packets, bytes, sha256, inOrder, gap, gapsOver40, gapsOver100 } of samples.filter(({ scenario }) => scenario === "song")) {
  console.log(`${player} song, rtt ${rtt}: ${packets} packets, ${bytes} bytes, sha256 ${sha256.slice(0, 16)}, in order ${inOrder}, gap ms p50 ${gap.p50.toFixed(1)} p99 ${gap.p99.toFixed(1)} max ${gap.max.toFixed(1)}, over 40 ms ${gapsOver40}, over 100 ms ${gapsOver100}`);
}
for (const { scenario, player, rtt, round, turn, at, lock, load, ...facts } of samples.filter(({ fault, refusal }) => fault && !refusal)) console.log(player, JSON.stringify(facts));
