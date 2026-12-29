#!/usr/bin/env python3
"""Print when each test program started and how long it ran, from a side-by-side job log.

timeline.py <log file> [seconds]: list programs that ran at least that long (default 3).
"""
import datetime
import re
import sys

with open(sys.argv[1], errors="replace") as handle:
    lines = [re.sub(r"\x1b\[[0-9;]*m", "", line) for line in handle]
at_least = float(sys.argv[2]) if len(sys.argv) > 2 else 3
starts, results = {}, {}
for line in lines:
    stamp = line.split(" ", 1)[0]
    if match := re.search(r"Running .*\((?:\S*/)?([\w-]+-[0-9a-f]{16})\)|^\S+ +Executable", line):
        starts.setdefault(match[1], []).append(datetime.datetime.fromisoformat(stamp[:19]))
    if match := re.search(r"(?:ok|FAILED) (\d{4})-(\S+) \(([^)]*)\)", line):
        results[int(match[1])] = (match[2], match[3])
first = min(min(times) for times in starts.values())
taken = {}
for number, (name, seconds) in sorted(results.items()):
    index = taken.setdefault(name, 0)
    taken[name] += 1
    times = starts.get(name, [])
    offset = (times[index] - first).total_seconds() if index < len(times) else -1
    took = re.search(r"([\d.]+)s$", seconds)
    value = float(took[1]) if took else None
    if value is None or value >= at_least:
        print(f"start {offset:5.0f}s  {f'{value:6.1f}s' if value is not None else seconds:>8}  {name.rpartition('-')[0]}")
