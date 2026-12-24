#!/usr/bin/env python3
"""Fail when CI leaves out a Rust test.

`check_skipped_tests.py <messages> <runs> <doc tests>` compares what the Test job compiled
with what it ran. It reads cargo's JSON messages, the runs that side_by_side.py recorded and
the list of ignored doc tests. Each compiled program then lists its tests, and lists them
again with the arguments of each run. A test is left out when Rust ignores it or when no run
selects it. Anything this cannot read is a failure.
"""

from collections import Counter
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
import os
from pathlib import Path
import re
import subprocess
import sys
from typing import NamedTuple

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import (
    JsonValue,
    decode_json,
    expect_list,
    expect_object,
    optional_str,
    require_bool,
    require_int,
    require_list,
    require_object,
    require_str,
)
sys.path.pop(0)

ROOT = Path(__file__).resolve().parents[2]


class Target(NamedTuple):
    crate: str
    kind: str
    name: str


@dataclass(frozen=True)
class ListedTest:
    name: str
    ignore: bool
    source_path: str
    start_line: int


def parse_listed_test(raw: object) -> ListedTest:
    obj = expect_object(raw, label="listed test")
    return ListedTest(
        name=require_str(obj, "name", label="listed test", non_empty=True),
        ignore=require_bool(obj, "ignore", label="listed test"),
        source_path=require_str(obj, "source_path", label="listed test", non_empty=True),
        start_line=require_int(obj, "start_line", label="listed test", low=1),
    )


def json_lines(path: str | Path) -> list[JsonValue]:
    try:
        lines = [decode_json(line) for line in Path(path).read_text(encoding="utf-8").splitlines()]
    except (OSError, ValueError, RecursionError) as error:
        sys.exit(f"{path} has unreadable JSON: {error}")
    return lines or sys.exit(f"{path} is empty")


def parse_runs(raw_runs: Sequence[object]) -> list[tuple[str, list[str]]]:
    parsed: list[tuple[str, list[str]]] = []
    for index, raw in enumerate(raw_runs):
        items = expect_list(raw, label=f"run[{index}]")
        if not items or not all(isinstance(part, str) for part in items):
            raise ValueError(f"run[{index}] must be a non-empty array of strings")
        strings = [part for part in items if isinstance(part, str)]
        parsed.append((strings[0], strings[1:]))
    return parsed


def test_programs(messages: Sequence[object], root: Path) -> dict[str, Target]:
    programs: dict[str, Target] = {}
    for index, raw in enumerate(messages):
        try:
            message = expect_object(raw, label=f"cargo message[{index}]")
            reason = require_str(message, "reason", label=f"cargo message[{index}]")
            if reason != "compiler-artifact":
                continue
            profile = require_object(message, "profile", label=f"cargo message[{index}]")
            is_test = require_bool(profile, "test", label=f"cargo message[{index}].profile")
            executable = optional_str(message, "executable", label=f"cargo message[{index}]")
            if not is_test or not executable:
                continue
            manifest_path = require_str(message, "manifest_path", label=f"cargo message[{index}]", non_empty=True)
            target = require_object(message, "target", label=f"cargo message[{index}]")
            raw_kinds = require_list(target, "kind", label=f"cargo message[{index}].target")
            if not all(isinstance(kind, str) for kind in raw_kinds):
                raise ValueError(f"cargo message[{index}].target.kind must be strings")
            kinds = [kind for kind in raw_kinds if isinstance(kind, str)]
            target_name = require_str(target, "name", label=f"cargo message[{index}].target", non_empty=True)
        except ValueError as error:
            sys.exit(f"invalid cargo message: {error}")
        crate = Path(manifest_path).parent.relative_to(root).as_posix()
        programs[executable] = Target(crate, ",".join(kinds), target_name)
    return programs or sys.exit("cargo compiled no test program")


def listed(program: str, arguments: Sequence[str] = ()) -> list[ListedTest]:
    """Return the tests the program selects for these arguments, ignored ones included."""
    done = subprocess.run(
        [program, *arguments, "-Z", "unstable-options", "--list", "--format", "json"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True, timeout=120, check=False,
        # Only the JSON list says where a test is and that it is ignored. Stable Rust hides it without this.
        env=os.environ | {"RUSTC_BOOTSTRAP": "1"},
    )
    try:
        decoded = [decode_json(line) for line in done.stdout.splitlines()]
        if len(decoded) < 2:
            raise ValueError("expected discovery header and completion footer")
        start = expect_object(decoded[0], label="discovery header")
        end = expect_object(decoded[-1], label="discovery footer")
        tests = [parse_listed_test(row) for row in decoded[1:-1]]
        complete = (
            require_str(start, "event", label="discovery header"),
            require_str(end, "event", label="discovery footer"),
            require_int(end, "total", label="discovery footer", low=0),
            require_int(end, "ignored", label="discovery footer", low=0),
        ) == (
            "discovery",
            "completed",
            len(tests),
            sum(test.ignore for test in tests),
        )
    except (ValueError, RecursionError) as error:
        sys.exit(f"{program} did not list its tests: {error}")
    if done.returncode or not complete:
        sys.exit(f"{program} printed an incomplete list of its tests")
    return tests


def sources(program: str, root: Path) -> set[Path]:
    """Return the files the compiler read to build the program."""
    rules = Path(program).with_name(Path(program).name + ".d").read_text(encoding="utf-8")
    return {(root / line[:-1].replace("\\ ", " ")).resolve() for line in rules.splitlines() if line.endswith(":")}


def ignored_doc_tests(path: str | Path) -> list[str]:
    text = Path(path).read_text(encoding="utf-8")
    names = re.findall(r"^(.+): test$", text, re.MULTILINE)
    totals = re.findall(r"^(\d+) tests?, \d+ benchmarks?$", text, re.MULTILINE)
    if not totals or sum(map(int, totals)) != len(names):
        sys.exit(f"{path} is not a complete list of doc tests")
    return names


def left_out(
    programs: Mapping[str, Target],
    runs: Sequence[object],
) -> tuple[list[tuple[Target, ListedTest]], int]:
    """Return each test that never runs with its target, and how many programs' tests there are."""
    try:
        parsed_runs = parse_runs(runs)
    except ValueError as error:
        sys.exit(f"invalid runs list: {error}")
    every: Counter[tuple[Target, str]] = Counter()
    ran: Counter[tuple[Target, str]] = Counter()
    tests: dict[tuple[Target, str], ListedTest] = {}
    for program, target in programs.items():
        found = listed(program)
        tests |= {(target, test.name): test for test in found}
        every |= Counter((target, test.name) for test in found)
    for program, arguments in parsed_runs:
        if program not in programs:
            sys.exit(f"CI ran {program}, which is not in cargo's messages")
        target = programs[program]
        ran |= Counter((target, test.name) for test in listed(program, arguments) if not test.ignore)
    return [(key[0], tests[key]) for key in (every - ran).elements()], every.total()


def problem(target: Target, test: ListedTest) -> str:
    cause = "`#[ignore]`" if test.ignore else "a `--skip` or a name filter"
    file = os.path.normpath(test.source_path)
    return (f"{target.crate} ({target.kind} {target.name}): {test.name} at {file}:{test.start_line} "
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
