#!/usr/bin/env python3
"""Fail when CI leaves out a Rust test.

`check_skipped_tests.py <messages> <runs> <doc tests>` compares what the Test job compiled
with what it ran. It reads cargo's JSON messages, the runs that side_by_side.py recorded and
the list of ignored doc tests. Each compiled program then lists its tests, and lists them
again with the arguments of each run. A test is left out when Rust ignores it or when no run
selects it. Anything this cannot read is a failure.
"""

from collections import Counter
import os
from pathlib import Path
import re
import subprocess
import sys
from typing import NamedTuple

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json
sys.path.pop(0)

ROOT = Path(__file__).resolve().parents[2]


class Target(NamedTuple):
    crate: str
    kind: str
    name: str


def json_lines(path):
    lines = [decode_json(line) for line in Path(path).read_text(encoding="utf-8").splitlines()]
    return lines or sys.exit(f"{path} is empty")


def test_programs(messages, root):
    programs = {}
    for message in messages:
        if message["reason"] == "compiler-artifact" and message["profile"]["test"] and message["executable"]:
            crate = Path(message["manifest_path"]).parent.relative_to(root).as_posix()
            target = message["target"]
            programs[message["executable"]] = Target(crate, ",".join(target["kind"]), target["name"])
    return programs or sys.exit("cargo compiled no test program")


def listed(program, arguments=()):
    """Return the tests the program selects for these arguments, ignored ones included."""
    done = subprocess.run(
        [program, *arguments, "-Z", "unstable-options", "--list", "--format", "json"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True, timeout=120,
        # Only the JSON list says where a test is and that it is ignored. Stable Rust hides it without this.
        env=os.environ | {"RUSTC_BOOTSTRAP": "1"},
    )
    try:
        start, *tests, end = [decode_json(line) for line in done.stdout.splitlines()]
        complete = (start["event"], end["event"], end["total"], end["ignored"]) == (
            "discovery", "completed", len(tests), sum(test["ignore"] for test in tests))
    except (KeyError, ValueError) as error:
        sys.exit(f"{program} did not list its tests: {error!r}")
    if done.returncode or not complete:
        sys.exit(f"{program} printed an incomplete list of its tests")
    return tests


def sources(program, root):
    """Return the files the compiler read to build the program."""
    rules = Path(program).with_name(Path(program).name + ".d").read_text(encoding="utf-8")
    return {(root / line[:-1].replace("\\ ", " ")).resolve() for line in rules.splitlines() if line.endswith(":")}


def ignored_doc_tests(path):
    text = Path(path).read_text(encoding="utf-8")
    names = re.findall(r"^(.+): test$", text, re.MULTILINE)
    totals = re.findall(r"^(\d+) tests?, \d+ benchmarks?$", text, re.MULTILINE)
    if not totals or sum(map(int, totals)) != len(names):
        sys.exit(f"{path} is not a complete list of doc tests")
    return names


def left_out(programs, runs):
    """Return each test that never runs with its target, and how many programs' tests there are."""
    every, ran, tests = Counter(), Counter(), {}
    for program, target in programs.items():
        found = listed(program)
        tests |= {(target, test["name"]): test for test in found}
        every |= Counter((target, test["name"]) for test in found)
    for program, *arguments in runs:
        if program not in programs:
            sys.exit(f"CI ran {program}, which is not in cargo's messages")
        target = programs[program]
        ran |= Counter((target, test["name"]) for test in listed(program, arguments) if not test["ignore"])
    return [(key[0], tests[key]) for key in (every - ran).elements()], every.total()


def problem(target, test):
    cause = "`#[ignore]`" if test["ignore"] else "a `--skip` or a name filter"
    file = os.path.normpath(test["source_path"])
    return (f"{target.crate} ({target.kind} {target.name}): {test['name']} at {file}:{test['start_line']} "
            f"never runs, because of {cause}")


def main(messages, runs, doc_tests, root=ROOT):
    programs = test_programs(json_lines(messages), root)
    skipped, total = left_out(programs, json_lines(runs))
    found = [problem(*test) for test in skipped]
    found += (f"the doc test {name} never runs, because of `ignore`" for name in ignored_doc_tests(doc_tests))

    compiled = {file for program in programs for file in sources(program, root)}
    # `--others` adds files that a CI step generates and git ignores.
    files = subprocess.run(["git", "ls-files", "-z", "--cached", "--others", "--", ":(glob)crates/*/tests/*.rs"],
                           cwd=root, check=True, stdout=subprocess.PIPE, text=True).stdout
    for path in filter(None, files.split("\0")):
        if (root / path).resolve() not in compiled:
            found.append(f"no program compiles {path}. Add it to the test list in its crate's Cargo.toml.")

    if found:
        print("\n".join(found), file=sys.stderr)
        print(f"\nProblems: {len(found)}. Every test must run in CI. This job has a disposable Postgres, "
              "so a database test needs no `#[ignore]`. There are no exceptions.", file=sys.stderr)
        return 1
    print(f"CI ran all {total} tests in {len(set(programs.values()))} programs.")
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    sys.exit(main(*sys.argv[1:]))
