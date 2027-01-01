#!/usr/bin/env python3
"""List surviving source lines whose tests stopped or started running them.

usage: compare_coverage.py REPO BASE_COMMIT HEAD_COMMIT BASE_LCOV HEAD_LCOV

Each LCOV is one file, or several joined by commas. Then a line ran when it ran
in any of them.

Lines are matched through `git diff`, so a line that only moved is still the
same line. A deleted line is not reported. Give the same commit twice to see
what differs between two runs of one version. The totals per crate go to stderr.
"deleted" counts the deleted or rewritten lines that ran before. Exits 1 when a
line was lost.
"""
import collections
import posixpath
import re
import subprocess
import sys


def read(paths):
    files, current = collections.defaultdict(dict), None
    for path in paths.split(","):
        with open(path, encoding="utf-8") as handle:
            for line in handle:
                if line.startswith("SF:"):
                    # A file that a test pulls in by path is listed as crates/x/tests/../src/y.rs.
                    current = files[posixpath.normpath(line[3:].strip())]
                elif line.startswith("DA:"):
                    if current is None:
                        raise ValueError(f"{path}: DA record before SF header")
                    number, hits = line[3:].split(",")[:2]
                    current[int(number)] = current.get(int(number), 0) + int(hits)
    return files


def survivors(repo, base, head):
    """For each changed file, a function from a base line to its head line."""
    renamed = subprocess.run(
        ["git", "-C", repo, "diff", "--name-only", "-M", "--diff-filter=R", base, head, "--", "*.rs"],
        capture_output=True, text=True, check=True).stdout
    if renamed:
        sys.exit(f"cannot follow lines into renamed files:\n{renamed}")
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


def main(repo, base, head, base_lcov, head_lcov):
    before, after, move = read(base_lcov), read(head_lcov), survivors(repo, base, head)
    changes, crates = collections.Counter(), collections.defaultdict(collections.Counter)
    for name in sorted(before):
        if "/src/" not in name and not name.startswith("src/"):
            continue
        crate = crates[name.split("/src/")[0]]
        for number, hits in sorted(before[name].items()):
            target = move(name, number)
            if target is None:
                crate["deleted"] += bool(hits)
                continue
            now = after.get(name, {}).get(target, 0)
            crate["kept"] += bool(hits)
            if bool(hits) != bool(now):
                change = "lost" if hits else "gained"
                changes[change] += 1
                crate[change] += 1
                print(change, f"{name}:{target}", hits, now, sep="\t")
    print("crate\tsurviving lines that ran before\tlost\tgained\tdeleted", file=sys.stderr)
    for name, crate in sorted(crates.items()):
        print(name, *(crate[key] for key in ("kept", "lost", "gained", "deleted")), sep="\t", file=sys.stderr)
    total = sum(crates.values(), collections.Counter())
    print("all", *(total[key] for key in ("kept", "lost", "gained", "deleted")), sep="\t", file=sys.stderr)
    print(f"{total['kept']} surviving lines ran before, {changes['lost']} lost, {changes['gained']} gained", file=sys.stderr)
    return 1 if changes["lost"] else 0


if __name__ == "__main__":
    if len(sys.argv) != 6:
        sys.exit(__doc__)
    sys.exit(main(*sys.argv[1:]))
