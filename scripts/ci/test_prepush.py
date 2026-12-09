"""Protect the tracked pre-push entry points and test real Git hook dispatch."""

import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


class PrepushTests(unittest.TestCase):
    def test_size_exception_is_head_bound_and_never_waives_hard_stop(self):
        enforce = runpy.run_path(str(ROOT / "scripts/prepush"))["enforce_size"]
        policy = {"count_files": lambda lines, _: (lines, 0, 1),
                  "gate_landed": lambda *_: False, "DEFAULT_HARD_STOP_THRESHOLD": 1000}
        with mock.patch.dict(os.environ, {"TWO_BOT_SIZE_EXCEPTION_HEAD": "candidate"}):
            enforce(policy, 401, "candidate")
            for lines, head in [(401, "new-head"), (1000, "candidate")]:
                with self.subTest(lines=lines, head=head), self.assertRaises(ValueError):
                    enforce(policy, lines, head)

    def test_python_311_syntax_check_parses_only_changed_python_files(self):
        check = runpy.run_path(str(ROOT / "scripts/prepush"))["python_311_syntax"]
        with tempfile.TemporaryDirectory() as temporary:
            python, rust = Path(temporary, "tool.py"), Path(temporary, "lib.rs")
            python.write_text("print(1)\n")
            script = Path(temporary, "tool")
            script.write_text("#!/usr/bin/env python3\nprint(1)\n")
            Path(temporary, "other").write_text("#!/bin/sh\necho python\n")
            rust.write_text("fn main() {}\n")
            missing = Path(temporary, "deleted.py")
            with mock.patch("shutil.which", return_value="/usr/bin/ruff"), \
                    mock.patch("subprocess.run") as run:
                check([python, script, Path(temporary, "other"), rust, missing])
                [call] = run.call_args_list
                self.assertEqual(call.args[0], ("/usr/bin/ruff", "check", "--isolated", "--no-cache",
                                                "--target-version", "py311", "--select", "E9",
                                                "--output-format", "concise", python, script))
                self.assertTrue(call.kwargs["check"])
                run.reset_mock()
                check([rust, missing])
                run.assert_not_called()
            # Without ruff the check is skipped, not an error.
            with mock.patch("shutil.which", return_value=None), mock.patch("subprocess.run") as run:
                check([python])
                run.assert_not_called()

if __name__ == "__main__":
    unittest.main()
