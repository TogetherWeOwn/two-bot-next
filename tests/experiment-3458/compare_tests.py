#!/usr/bin/env python3
"""Reconcile every test result of two coverage.sh runs.

usage: compare_tests.py BEFORE_OUTDIR AFTER_OUTDIR > changed.tsv

A result is one line that cargo printed for one test. The same test counts
twice when it is ignored in the default run and executed in the opt-in run, so
results are matched by run, test program, test name and outcome, with counts.
Prints the results that differ. The totals go to stderr, checked against the
summary line that every test program prints. It also counts the tests that fail
in both runs with the same message, long numbers and folders aside. Exits 1 when
a total does not add up.
"""
import collections
import pathlib
import re
import sys

OUTCOMES = ("ok", "FAILED", "ignored")


PANIC = re.compile(r"^thread '(\S+)' \(\d+\) panicked at .*:\n((?:.+\n)+?)(?=note:|\n|stack)", re.M)
# A test can also fail by returning an error, which is printed below its name.
RETURNED = re.compile(r"^---- (\S+) stdout ----\n(?:(?!----).*\n)*?(Error: .+)$", re.M)


def failures(folder):
    """The first message of each failed test."""
    messages = {}
    for log in sorted(pathlib.Path(folder).glob("tests-*.log")):
        text = log.read_text(errors="replace")
        for test, message in PANIC.findall(text) + RETURNED.findall(text):
            messages.setdefault(test, re.sub(r"/\S+/crates/|\d{4,}", "", message))
    return messages


def read(folder):
    results, summary = collections.Counter(), collections.Counter()
    for log in sorted(pathlib.Path(folder).glob("tests-*.log")):
        run, program, test = log.stem.removeprefix("tests-"), None, None
        for line in log.read_text(errors="replace").splitlines():
            if match := re.match(r"\s+Running (?:unittests )?(\S+) \(.*/build/([^/]+)/", line):
                program = f"{match[2]} {match[1]}"
            elif match := re.match(r"\s+Running (?:unittests )?(\S+) \(.*/deps/(\w+)-", line):
                program = f"{match[2]} {match[1]}"
            elif match := re.match(r"test (.+?) \.\.\. (?:.*\s)?(ok|FAILED|ignored)\b", line):
                results[run, program, match[1], match[2]] += 1
            elif match := re.match(r"test (.+?) \.\.\. ", line):
                test = match[1]  # it started a program that printed here, so the outcome is on a later line
            elif test and line in OUTCOMES:
                results[run, program, test, line] += 1
                test = None
            elif match := re.match(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored", line):
                for outcome, count in zip(OUTCOMES, match.groups()):
                    summary[run, outcome] += int(count)
    listed = collections.Counter()
    for (run, _, _, outcome), count in results.items():
        listed[run, outcome] += count
    if not summary or +summary != +listed:
        sys.exit(f"{folder}: the listed tests {dict(listed)} do not match the summaries {dict(summary)}")
    return results, listed


def main(before, after):
    (old, old_totals), (new, new_totals) = read(before), read(after)
    gone, added = old - new, new - old
    print("change\trun\tprogram\ttest\toutcome\tresults")
    for label, side in (("removed", gone), ("added", added)):
        for key, count in sorted(side.items()):
            print(label, *key, count, sep="\t")
    row = "{:<8} {:<8} {:>7} {:>8} {:>6} {:>7}".format
    print(row("run", "outcome", "before", "removed", "added", "after"), file=sys.stderr)
    total = collections.Counter()
    for run in ("default", "opt-in"):
        for outcome in OUTCOMES:
            key = run, outcome
            removed = sum(c for k, c in gone.items() if (k[0], k[3]) == key)
            extra = sum(c for k, c in added.items() if (k[0], k[3]) == key)
            values = old_totals[key], removed, extra, new_totals[key]
            assert values[0] - values[1] + values[2] == values[3]
            total.update(dict(enumerate(values)))
            print(row(*key, *values), file=sys.stderr)
    print(row("all", "", *(total[i] for i in range(4))), file=sys.stderr)
    failed = {key[2] for key in old & new if key[3] == "FAILED"}
    first, second = failures(before), failures(after)
    same = [test for test in failed if test in first and first[test] == second.get(test)]
    print(f"{len(failed)} tests fail in both, {len(same)} of them with the same message", file=sys.stderr)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(*sys.argv[1:])
