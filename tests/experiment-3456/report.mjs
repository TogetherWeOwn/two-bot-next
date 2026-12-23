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
const groups = Map.groupBy(samples.filter(({ ms, steps }) => ms && steps), ({ scenario, rtt }) => `${scenario} ${rtt}`);
const order = [...new Set(samples.map(({ player }) => player))];
const ms = (value) => value.toFixed(0).padStart(6);

console.log("scenario   rtt  player     n  median    p25    p75    min    max   control>audio  handshakes");
for (const [name, rows] of groups) {
  const [scenario, rtt] = name.split(" ");
  const medians = [];
  for (const player of order) {
    const mine = rows.filter((row) => row.player === player);
    if (!mine.length) continue;
    const total = spread(mine.map((row) => row.ms)), inside = spread(mine.map((row) => row.ms - row.steps.control));
    const handshakes = mine.reduce((sum, row) => sum + Object.values(row.handshakes).reduce((a, b) => a + b, 0), 0) / mine.length;
    medians.push(total.median);
    console.log(`${scenario.padEnd(8)} ${rtt.padStart(5)}  ${player.padEnd(8)} ${String(total.n).padStart(3)}  ${[total.median, total.p25, total.p75, total.low, total.high].map(ms).join(" ")}  ${ms(inside.median)}         ${handshakes.toFixed(1)}`);
  }
  if (order.length !== 2 || medians.length !== 2) continue;
  const [before, after] = order.map((player) => rows.filter((row) => row.player === player).map((row) => row.ms));
  const pairs = before.slice(0, after.length).map((value, i) => [value, after[i]]);
  const saved = spread(pairs.map(([before, after]) => before - after));
  console.log(`${" ".repeat(16)}${(medians[0] / medians[1]).toFixed(2)}x. Saved per pair: median ${saved.median.toFixed(0)}, ${saved.low.toFixed(0)} to ${saved.high.toFixed(0)} ms, faster in ${pairs.filter(([before, after]) => after < before).length} of ${pairs.length}`);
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

for (const row of samples.filter(({ scenario }) => scenario === "refused")) console.log(`${row.player} refused, rtt ${row.rtt}, ${row.reason}, ${row.when}: ${row.ok ? "ok" : `FAILED ${JSON.stringify(row)}`}`);
for (const { player, rtt, packets, bytes, sha256, inOrder, gap, gapsOver40, gapsOver100 } of samples.filter(({ scenario }) => scenario === "song")) {
  console.log(`${player} song, rtt ${rtt}: ${packets} packets, ${bytes} bytes, sha256 ${sha256.slice(0, 16)}, in order ${inOrder}, gap ms p50 ${gap.p50.toFixed(1)} p99 ${gap.p99.toFixed(1)} max ${gap.max.toFixed(1)}, over 40 ms ${gapsOver40}, over 100 ms ${gapsOver100}`);
}
