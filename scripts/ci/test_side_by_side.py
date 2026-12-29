import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

RUNNER = Path(__file__).with_name("side_by_side.py")
RUNNER_VARIABLE = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER"
MEET = """
touch "$1.here"
for attempt in $(seq 100); do [ -e "$2.here" ] && exit 0; sleep 0.1; done
exit 1
"""
ALONE = """
mkdir busy || exit 1
sleep 0.3
rmdir busy
"""


class SideBySideTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)

    def runner(self, *arguments: str, **environment: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(RUNNER), *arguments], cwd=self.folder, capture_output=True, text=True, timeout=60,
            env=os.environ | {"SIDE_BY_SIDE_DIR": str(self.folder / "state"), RUNNER_VARIABLE: "set"} | environment)

    def start(self, name: str, script: str, *arguments: str, **environment: str) -> None:
        program = self.folder / f"{name}-0123456789abcdef"
        program.write_text(f"#!/bin/sh\n{script}\n")
        program.chmod(0o755)
        self.assertEqual(self.runner("start", str(program), *arguments, **environment).returncode, 0)

    def test_programs_overlap(self):
        self.start("first", MEET, "first", "second")
        self.start("second", MEET, "second", "first")
        result = self.runner("finish")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("2 programs passed, 0 failed", result.stdout)

    def test_programs_that_share_database_roles_do_not_overlap(self):
        self.start("database_roles", ALONE, CARGO_PKG_NAME="two-bot-core")
        self.start("staging_migrate_db", ALONE, CARGO_PKG_NAME="two-bot-cutover")
        self.assertEqual(self.runner("finish").returncode, 0)

    def test_a_program_that_holds_the_server_runs_alone(self):
        shares = '[ -e alone ] && exit 1; mkdir "$1"; sleep 0.3; [ ! -e alone ]; code=$?; rmdir "$1"; exit $code'
        self.start("other", shares, "sharing-1")
        self.start("it", "ls | grep sharing && exit 1; mkdir alone; sleep 0.3; rmdir alone",
                   CARGO_PKG_NAME="two-bot-testsupport")
        self.start("another", shares, "sharing-2")
        result = self.runner("finish")
        self.assertIn("3 programs passed, 0 failed", result.stdout)

    def test_the_busy_rollback_programs_run_alone_after_the_others(self):
        self.start("first", MEET, "first", "last")
        for name in ("gateway_milestone_rollback", "rollback_erased_members"):
            self.start(name, f"[ -e last.done ] || exit 1\n{ALONE}", CARGO_PKG_NAME="two-bot-cutover")
        self.start("last", "touch last.here; sleep 0.5; touch last.done")
        self.assertIn("4 programs passed, 0 failed", self.runner("finish").stdout)

    def test_a_program_that_holds_the_server_needs_no_slot(self):
        self.start("it", "touch server.done", CARGO_PKG_NAME="two-bot-testsupport", SIDE_BY_SIDE_SLOTS="0")
        for _ in range(100):
            if (self.folder / "server.done").exists():
                return
            time.sleep(0.1)
        self.fail("waits for a slot that others can hold while they wait for the server")

    def test_waiting_for_a_turn_does_not_keep_a_slot(self):
        slots = {"SIDE_BY_SIDE_SLOTS": "2"}
        wait = 'for attempt in $(seq 100); do [ -e third.done ] && exit 0; sleep 0.1; done; exit 1'
        self.start("database_roles", wait, CARGO_PKG_NAME="two-bot-core", **slots)
        self.start("staging_migrate_db", "true", CARGO_PKG_NAME="two-bot-cutover", **slots)
        self.start("third", "touch third.done", **slots)
        self.assertIn("3 programs passed, 0 failed", self.runner("finish").stdout)

    def test_one_failure_fails_the_step_and_shows_its_output(self):
        self.start("broken", "echo 'assertion failed: made up' >&2; exit 101")
        self.start("healthy", "true")
        result = self.runner("finish")
        self.assertEqual(result.returncode, 1)
        self.assertIn("assertion failed: made up", result.stdout)
        self.assertRegex(result.stdout, r"::error::\d+-broken-0123456789abcdef: 101, [\d.]+s")

    def test_a_program_that_could_not_start_or_was_killed_fails_the_step(self):
        self.start("killed", "kill -9 $$")
        self.assertEqual(self.runner("finish").returncode, 1)
        self.assertEqual(self.runner("start", str(self.folder / "missing-0")).returncode, 0)
        self.assertEqual(self.runner("finish").returncode, 1)

    def test_no_programs_at_all_fails_the_step(self):
        self.assertEqual(self.runner("finish").returncode, 1)

    def test_programs_get_cargos_arguments_folder_and_environment(self):
        self.start("echo", f'echo "$PWD|$1|$2|$FROM_CARGO|${{{RUNNER_VARIABLE}-unset}}"', "--skip", "a b",
                   FROM_CARGO="yes")
        result = self.runner("finish")
        self.assertIn(f"{self.folder.resolve()}|--skip|a b|yes|unset", result.stdout)


if __name__ == "__main__":
    unittest.main()
