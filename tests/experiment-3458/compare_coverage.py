#!/usr/bin/env python3
"""List surviving source lines that tests ran before the cuts and not after.

usage: compare_coverage.py REPO BASE_COMMIT HEAD_COMMIT BASE_LCOV HEAD_LCOV...

Lines are matched through `git diff`, so a line that only moved is still the
same line. A deleted line is not reported. Exits 1 when any line is listed.

Some tests draw random input, so two runs of one commit reach slightly
different lines. Pass several runs of the head commit: a line is listed only
when none of them reached it.
"""
import collections
import re
import subprocess
import sys


def read(path):
    files, current = collections.defaultdict(dict), None
    for line in open(path):
        if line.startswith("SF:"):
            current = files[line[3:].strip()]
        elif line.startswith("DA:"):
            number, hits = line[3:].split(",")[:2]
            current[int(number)] = current.get(int(number), 0) + int(hits)
    return files


def survivors(repo, base, head):
    """For each changed file, a function from a base line to its head line."""
    diff = subprocess.run(
        ["git", "-C", repo, "diff", "-U0", "--no-renames", base, head, "--", "*.rs"],
        capture_output=True, text=True, check=True).stdout
    hunks, name = collections.defaultdict(list), None
    for line in diff.splitlines():
        if line.startswith("--- "):
            name = line[6:]
        elif match := re.match(r"@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@", line):
            start, count, _, added = (int(x) if x is not None else 1 for x in match.groups())
            hunks[name].append((start, count, added))

    def move(name, number):
        shift = 0
        for start, count, added in hunks.get(name, ()):
            first = start if count else start + 1
            if number < first:
                break
            if number < first + count:
                return None
            shift += added - count
        return number + shift
    return move


def main(repo, base, head, base_lcov, *head_lcovs):
    before, move = read(base_lcov), survivors(repo, base, head)
    after = [read(path) for path in head_lcovs]
    kept = lost = 0
    for name in sorted(before):
        if "/src/" not in name and not name.startswith("src/"):
            continue
        for number, hits in sorted(before[name].items()):
            target = move(name, number)
            if not hits or target is None:
                continue
            kept += 1
            if not any(run.get(name, {}).get(target) for run in after):
                lost += 1
                print(f"{name}:{target}")
    print(f"{kept} surviving lines ran before, {lost} of them no longer run", file=sys.stderr)
    return 1 if lost else 0


if __name__ == "__main__":
    if len(sys.argv) < 6:
        sys.exit(__doc__)
    sys.exit(main(*sys.argv[1:]))
