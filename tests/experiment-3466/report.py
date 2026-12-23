"""Print the medians, ranges and savings in measure.py results as Markdown.

    python3 report.py RESULT.json [RESULT.json ...]

Several files are pooled. Savings are against the build named `main`.
"""

import collections
import json
import statistics
import sys

COSTS = (("CPU seconds per hour", "cpu_us", 1e6, True), ("Network MB per hour", "wire_bytes", 1e6, True),
         ("Network packets per hour", "wire_packets", 1, True), ("Context switches per hour", "switches", 1, True),
         ("Resident memory, MB", "rss_kib", 1e6 / 1024, False), ("Private memory, MB", "anon_kib", 1e6 / 1024, False),
         ("Private memory with swap, MB", "owned_kib", 1e6 / 1024, False))
COUNTS = ("heartbeats", "pg_round_trips", "pg_connections", "pg_up_bytes", "pg_down_bytes", "probe_down_bytes",
          "gateway_up_bytes", "gateway_down_bytes", "rest_calls", "rest_down_bytes")


def spread(values, digits=3):
    show = lambda value: f"{value:,.{digits if value < 100 else 0}f}"
    return f"{show(statistics.median(values))} ({show(min(values))} to {show(max(values))})"


def table(head, rows):
    for line in (head, ["---"] * len(head), *rows):
        print("| " + " | ".join(line) + " |")
    print()


def main():
    builds = collections.defaultdict(list)
    for path in sys.argv[1:]:
        with open(path) as file:
            for row in json.load(file)["rows"]:
                builds[row["build"]].append(row)
    print("Median (lowest to highest). Bots per build: " + ", ".join(f"{name} {len(rows)}" for name, rows in builds.items()) + ".\n")

    rows = []
    for label, key, unit, hourly in COSTS:
        if not all(key in row for found in builds.values() for row in found):
            continue
        value = {name: [row[key] / unit * (3600 / row["seconds"] if hourly else 1) for row in found] for name, found in builds.items()}
        base = statistics.median(value["main"])
        rows.append([label, *(spread(v) + ("" if name == "main" else f", {statistics.median(v) / base - 1:+.1%}") for name, v in value.items())])
    table(["Cost", *builds], rows)

    table(["Count per hour", *builds], [[key, *(f"{statistics.median(row['count'].get(key, 0) * 3600 / row['seconds'] for row in found):,.0f}"
                                                for found in builds.values())] for key in COUNTS])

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


if __name__ == "__main__":
    main()
