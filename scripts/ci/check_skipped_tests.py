#!/usr/bin/env python3
"""Fail when CI leaves out a Rust test that is not a named exception.

`check_skipped_tests.py <messages> <runs> <doc tests>` compares what the Test job compiled
with what it ran. It reads cargo's JSON messages, the runs that side_by_side.py recorded and
the list of ignored doc tests. Each compiled program then lists its tests, and lists them
again with the arguments of each run. A test is left out when Rust ignores it or when no run
selects it. Anything this cannot read is a failure.
"""

from collections import Counter
import datetime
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
EXPIRES = datetime.date(2027, 1, 31)
# Test file -> test -> tracking ref. No maintainer has approved these. Delete a test here when
# it runs in CI again. Never add one.
EXCEPTIONS = {
    "crates/store/tests/backfill_audit_log.rs": {
        "audit_log_pagination_limit_1_to_100_before_after_covers_45d_window": "TOG-22948",
        "audit_log_requests_ride_rate_limit_client_never_direct_rest": "TOG-22948",
        "audit_cursor_persists_per_window_and_resumes_mid_window": "TOG-22948",
        "audit_rows_hold_ids_timestamps_enums_only": "TOG-22948",
        "audit_429_retry_after_pauses_without_losing_place": "TOG-22948",
    },
    "crates/store/tests/backfill_event_users_reactions_pins.rs": {
        "event_users_paginate_through_rate_limit_client_with_max_100": "TOG-22951",
        "reaction_users_paginate_through_rate_limit_client": "TOG-22951",
        "pins_list_through_rate_limit_client_persists_metadata_only": "TOG-22951",
        "blocklisted_users_skipped_for_per_user_rows_while_aggregates_keep_counting": "TOG-22951",
        "persisted_rows_hold_ids_timestamps_enums_only": "TOG-22951",
        "resume_continues_from_persisted_cursors_per_family": "TOG-22951",
    },
    "crates/store/tests/backfill_bans_invites_onboarding.rs": {
        "bans_fetch_applies_blocklist_and_counts_everyone": "TOG-22952",
        "invite_rows_hold_metadata_only": "TOG-22952",
        "onboarding_rows_hold_ids_enums_metadata_only": "TOG-22952",
        "bans_invites_onboarding_resume_continues_from_persisted_cursors": "TOG-22952",
    },
}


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
        # Only the JSON list has the ignore reason, and stable Rust hides it without this.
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


def problems(skipped):
    """Compare the tests that never run with the exceptions."""
    count = Counter()
    for target, test in skipped:
        name, file = test["name"], os.path.normpath(test["source_path"])
        stem = Path(file).stem
        # share_test_programs.py moves a test file into its crate's `it` program as this module.
        exception = file, name if target.name == stem else name.removeprefix(f"suites::{stem}::")
        ref = EXCEPTIONS.get(file, {}).get(exception[1])
        if ref is None:
            cause = "`#[ignore]`" if test["ignore"] else "a `--skip` or a name filter"
            yield (f"{target.crate} ({target.kind} {target.name}): {name} at {file}:{test['start_line']} "
                   f"never runs, because of {cause}")
            continue
        count[exception] += 1
        ending = f", {ref}; expires {EXPIRES}; approved by pending"
        if not test["ignore"] or not test["ignore_message"].endswith(ending):
            yield f"{file}: the ignore reason of {exception[1]} must end with {ending!r}"
    for file, names in EXCEPTIONS.items():
        for name in names:
            if count[file, name] != 1:
                yield (f"{file}: {name} is in EXCEPTIONS, but {count[file, name]} tests that never run have "
                       "that name. If it runs in CI now, delete it from EXCEPTIONS.")


def main(messages, runs, doc_tests, root=ROOT):
    programs = test_programs(json_lines(messages), root)
    skipped, total = left_out(programs, json_lines(runs))
    found = list(problems(skipped))
    found += (f"the doc test {name} never runs, because of `ignore`" for name in ignored_doc_tests(doc_tests))

    compiled = {file for program in programs for file in sources(program, root)}
    tracked = subprocess.run(["git", "ls-files", "-z", "--", ":(glob)crates/*/tests/*.rs"],
                             cwd=root, check=True, stdout=subprocess.PIPE, text=True).stdout
    for path in filter(None, tracked.split("\0")):
        if (root / path).resolve() not in compiled:
            found.append(f"no program compiles {path}. Add it to the test list in its crate's Cargo.toml.")
    if EXCEPTIONS and datetime.date.today() > EXPIRES:
        found.append(f"the tests in EXCEPTIONS had to run in CI by {EXPIRES}")

    if found:
        print("\n".join(found), file=sys.stderr)
        print(f"\nProblems: {len(found)}. Every test must run in CI. This job has a disposable Postgres, "
              "so a database test needs no `#[ignore]`. A new test gets no exception.", file=sys.stderr)
        return 1
    print(f"CI ran {total - len(skipped)} of the {total} tests in {len(set(programs.values()))} programs.")
    if skipped:
        print(f"No maintainer has approved the {len(skipped)} it left out. They must run by {EXPIRES}.")
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    sys.exit(main(*sys.argv[1:]))
