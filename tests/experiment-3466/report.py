"""Print the medians, ranges and savings in measure.py results as Markdown.

    python3 report.py RESULT.json [RESULT.json ...]

Several files are pooled. Savings are against the build named `main`. The shuffle test
says how often a random split of the same bots shows a median gap at least this large.

When a server runs out of memory, every program on it is charged for the cleanup. The
stand-in shows that: it does almost nothing, so a 30-second sample in which one of its
bots used 5 ms or more is called disturbed. The quiet CPU row leaves those samples out,
for every build alike.
"""

import collections
import json
import random
import statistics
import sys

COSTS = (("CPU seconds per hour", "cpu_us", 1e6, True), ("Quiet CPU seconds per hour", "quiet_cpu_us", 1e6, True),
         ("Network MB per hour", "wire_bytes", 1e6, True),
         ("Network packets per hour", "wire_packets", 1, True), ("Context switches per hour", "switches", 1, True),
         ("Resident memory, MB", "rss_kib", 1e6 / 1024, False), ("Private memory, MB", "anon_kib", 1e6 / 1024, False),
         ("Private memory with swap, MB", "owned_kib", 1e6 / 1024, False))
COUNTS = ("heartbeats", "probe_readyz_200", "probe_metrics_200", "probe_failed", "pg_round_trips", "pg_connections", "pg_up_bytes", "pg_down_bytes", "probe_down_bytes",
          "gateway_up_bytes", "gateway_down_bytes", "rest_calls", "rest_down_bytes")
JOBS = (("Login checks", "sql", "SELECT left(encode(sha256("), ("Settings checks", "sql", "SELECT revision, xmin"),
        ("Member counter writes", "sql", "WITH snapshot_write AS"), ("Rank rewrites", "sql", "DELETE FROM member_ranks"),
        ("Event reads", "rest", "GET /guilds/:id/scheduled-events"), ("Member list downloads", "rest", "GET /guilds/:id/members"))


def show(value, digits=3, sign=""):
    return f"{value:{sign},.{digits if abs(value) < 100 else 0}f}"


def finished(values):
    return [value for value in values if value is not None]


def spread(values, digits=3):
    done = finished(values)
    lost = f", {len(values) - len(done)} timed out" if len(done) < len(values) else ""
    if not done:
        return "none finished" + lost
    return f"{show(statistics.median(done), digits)} ({show(min(done), digits)} to {show(max(done), digits)}){lost}"


def shuffle_test(one, two, rounds=20000):
    gap = lambda values: abs(statistics.median(values[:len(one)]) - statistics.median(values[len(one):]))
    both, chance = [*one, *two], random.Random(3466)
    seen = gap(both)
    return sum(gap(chance.sample(both, len(both))) >= seen for _ in range(rounds)) / rounds


def table(head, rows):
    for line in (head, ["---"] * len(head), *rows):
        print("| " + " | ".join(line) + " |")
    print()


def main():
    builds = collections.defaultdict(list)
    for path in sys.argv[1:]:
        with open(path) as file:
            window = json.load(file)["rows"]
        canary = [row["cpu_us_per_sample"] for row in window if row["build"] == "floor" and "cpu_us_per_sample" in row]
        quiet = [max(sample) < 5000 for sample in zip(*canary)]
        if canary:
            print(f"{path}: {quiet.count(False)} of {len(quiet)} samples disturbed\n")
        for row in window:
            builds[row["build"]].append(row)
            if any(quiet):
                kept = [us for us, keep in zip(row["cpu_us_per_sample"], quiet) if keep]
                row["quiet_cpu_us"] = sum(kept) * len(quiet) / len(kept)
    print("Median (lowest to highest). Bots per build: " + ", ".join(f"{name} {len(rows)}" for name, rows in builds.items()) + ".\n")

    rows = []
    for label, key, unit, hourly in COSTS:
        if not all(key in row for found in builds.values() for row in found):
            continue
        value = {name: [row[key] / unit * (3600 / row["seconds"] if hourly else 1) for row in found] for name, found in builds.items()}
        base = statistics.median(value["main"])
        rows.append([label, *(spread(v) + ("" if name == "main" else f", {show(statistics.median(v) - base, sign='+')}, {statistics.median(v) / base - 1:+.1%}") for name, v in value.items())])
    table(["Cost", *builds], rows)

    table(["Count per hour", *builds], [[key, *(f"{statistics.median(row['count'].get(key, 0) * 3600 / row['seconds'] for row in found):,.0f}"
                                                for found in builds.values())] for key in COUNTS])

    real = {name: found for name, found in builds.items() if any(row["sql"] for row in found)}
    table(["Runs in the window, lowest to highest", *real], [[label, *(
        "{} to {}".format(*(pick(sum(n for text, n in row[kind].items() if text.startswith(start)) for row in found) for pick in (min, max)))
        for found in real.values())] for label, kind, start in JOBS])

    timed = {name: found for name, found in builds.items() if "first_command_ms" in found[0]}
    table(["After the idle window", *timed], [
        ["First command, ms", *(spread([row["first_command_ms"] for row in found], 1) for found in timed.values())],
        ["Next commands, ms", *(spread([ms for row in found for ms in row["next_command_ms"]], 1) for found in timed.values())],
        ["First voice join, ms", *(spread([row["first_voice_join_ms"] for row in found], 1) for found in timed.values())],
        ["Start to ready, s", *(spread([row["ready_seconds"] for row in found], 2) for found in timed.values())],
        ["`/readyz` status", *(", ".join(map(str, sorted({row["ready_after"] for row in found}))) for found in timed.values())],
        ["Database login check", *(", ".join(sorted({row["login"] for row in found})) for found in timed.values())],
        ["Failing jobs", *(str(sum(len(row["failing_jobs"]) for row in found)) for found in timed.values())],
    ])
    for name in timed.keys() - {"main"}:
        for key in ("first_command_ms", "first_voice_join_ms", "ready_seconds"):
            pair = [finished(row[key] for row in timed[build]) for build in ("main", name)]
            if all(pair):
                print(f"Shuffle test, main against {name}, {key}: p = {shuffle_test(*pair):.2f}")


if __name__ == "__main__":
    main()
