#!/usr/bin/env python3
"""Run programs side by side in separate processes instead of one at a time.

`side_by_side.py start <program> <arguments>` waits for a free slot, starts the program in
the background and returns. As cargo's target runner it does that for every test program.
`side_by_side.py finish` waits for all of them, prints their output and fails if any failed.
Each start is also recorded in runs.jsonl, for check_skipped_tests.py.
"""

import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
import time

SLOTS = int(os.environ.get("SIDE_BY_SIDE_SLOTS", "4"))
TIMEOUT_SECONDS = 900
RUNNER_VARIABLE = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER"
# Every database on the test server shares its roles and template1, so these programs take a
# lock for themselves. Only one program with the same lock runs at a time.
EXCLUSIVE = {
    ("two-bot-core", "database_roles"): "roles",
    ("two-bot-cutover", "staging_migrate_db"): "roles",
    # Busy on every core for minutes. Side by side, their statements ran into time limits.
    ("two-bot-cutover", "it"): "cutover",
    ("two-bot-cutover", "gateway_milestone_rollback"): "cutover",
    ("two-bot-cutover", "rollback_erased_members"): "cutover",
    # Holds a session on template1, which stops every CREATE DATABASE meanwhile.
    ("two-bot-testsupport", "it"): "server",
}
# The bot's tests need most of the time limit, so programs with this lock wait until they
# are done. Next to the busy ones they were stopped on slow machines.
SHARED = {("two-bot", "two_bot"): "cutover"}


def state_folder():
    folder = Path(os.environ["SIDE_BY_SIDE_DIR"])
    folder.mkdir(parents=True, exist_ok=True)
    return folder


def lock(path, mode=fcntl.LOCK_EX):
    handle = open(path, "a")
    try:
        fcntl.flock(handle, mode)
    except BlockingIOError:
        handle.close()
        return None
    return handle


def free_slot(folder):
    while True:
        for number in range(SLOTS):
            slot = lock(folder / f"slot-{number}", fcntl.LOCK_EX | fcntl.LOCK_NB)
            if slot:
                return slot
        time.sleep(0.02)


def run(command, log):
    environment = {name: value for name, value in os.environ.items() if name != RUNNER_VARIABLE}
    started = time.monotonic()
    with open(log, "wb") as output:
        try:
            code = subprocess.run(command, stdin=subprocess.DEVNULL, stdout=output,
                                  stderr=subprocess.STDOUT, env=environment,
                                  timeout=TIMEOUT_SECONDS).returncode
        except subprocess.TimeoutExpired:
            code = f"timed out after {TIMEOUT_SECONDS}s"
        except OSError as error:
            code = f"did not start: {error}"
    log.with_suffix(".result").write_text(f"{code}\n{time.monotonic() - started:.1f}\n")


def start(command):
    folder = state_folder()
    running = lock(folder / "running", fcntl.LOCK_SH)
    name = Path(command[0]).name.rpartition("-")[0]
    program = (os.environ.get("CARGO_PKG_NAME"), name)
    exclusive = EXCLUSIVE.get(program)
    # A program that waits for its turn must not keep a slot from the others.
    slot = None if exclusive else free_slot(folder)
    # Taken before this returns, so that every later program finds it.
    shared = lock(folder / SHARED[program], fcntl.LOCK_SH) if program in SHARED else None
    number = len(list(folder.glob("*.log")))
    log = folder / f"{number:04}-{Path(command[0]).name}.log"
    log.touch()
    with open(folder / "runs.jsonl", "a") as runs:
        runs.write(json.dumps(command) + "\n")
    if os.fork():
        return 0
    os.setsid()
    quiet = os.open(os.devnull, os.O_RDWR)
    for stream in (0, 1, 2):
        os.dup2(quiet, stream)
    try:
        held = [running, slot, shared]
        if exclusive:
            held.append(lock(folder / exclusive))
        if exclusive != "server":
            held.append(lock(folder / "server", fcntl.LOCK_SH))
        if exclusive:
            held.append(free_slot(folder))
        run(command, log)
    finally:
        os._exit(0)


def finish():
    folder = state_folder()
    everything = lock(folder / "running")
    logs = sorted(folder.glob("*.log"))
    failed = []
    for log in logs:
        result = log.with_suffix(".result")
        code, seconds = result.read_text().split("\n")[:2] if result.exists() else ("no result", "?")
        if code != "0":
            failed.append((log, f"{code}, {seconds}s"))
            continue
        print(f"::group::ok {log.stem} ({seconds}s)\n{log.read_text(errors='replace')}\n::endgroup::")
    for log, code in failed:
        print(f"FAILED {log.stem} ({code})\n{log.read_text(errors='replace')}")
    for log in folder.glob("*.log"):
        log.unlink()
        log.with_suffix(".result").unlink(missing_ok=True)
    everything.close()
    print(f"{len(logs) - len(failed)} programs passed, {len(failed)} failed")
    for log, code in failed:
        print(f"::error::{log.stem}: {code}")
    return 1 if failed or not logs else 0


if __name__ == "__main__":
    if len(sys.argv) > 2 and sys.argv[1] == "start":
        sys.exit(start(sys.argv[2:]))
    if sys.argv[1:] == ["finish"]:
        sys.exit(finish())
    sys.exit(__doc__)
