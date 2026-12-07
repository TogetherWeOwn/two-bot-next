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

    def test_size_gate_reads_the_required_gate_pin(self):
        source = (ROOT / "scripts/prepush").read_text()
        self.assertIn('Path(".github/workflows/supply-chain.yml")', source)
        self.assertRegex((ROOT / ".github/workflows/supply-chain.yml").read_text(),
                         r"TogetherWeOwn/\.github/\.github/workflows/pr-size-gate\.yml@[0-9a-f]{40}")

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

    def test_tracked_executable_entry_points(self):
        for name in (".githooks/pre-push", "scripts/prepush"):
            with self.subTest(name=name):
                mode = subprocess.check_output(["git", "ls-files", "-s", "--", name], cwd=ROOT, timeout=10)
                self.assertTrue(mode.startswith(b"100755 "))
                self.assertTrue(os.access(ROOT / name, os.X_OK))

    def test_git_push_runs_gate_and_preserves_previous_hook_in_linked_worktree(self):
        with tempfile.TemporaryDirectory() as temporary:
            scratch = Path(temporary)
            repo, worktree, remote = (scratch / name for name in ("repo", "linked", "remote"))
            previous = scratch / "old-hooks"
            previous.mkdir()
            legacy = previous / "pre-push"
            legacy.write_text(
                '#!/bin/sh\ncat > .git-hook-input\n.githooks/pre-push "$@" < .git-hook-input\n'
            )
            legacy.chmod(0o755)
            subprocess.run(["git", "init", "-q", "--bare", remote], check=True, timeout=10)
            subprocess.run(["git", "init", "-q", "-b", "main", repo], check=True, timeout=10)

            def git(*args, cwd=repo, check=True):
                return subprocess.run(
                    ["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", *args],
                    cwd=cwd, check=check, capture_output=True, timeout=15,
                )

            git("config", "core.hooksPath", previous)
            git("remote", "add", "origin", remote)
            for name in (".githooks/pre-push", "scripts/prepush"):
                (repo / name).parent.mkdir(exist_ok=True)
                shutil.copy2(ROOT / name, repo / name)
            git("add", ".")
            git("commit", "-qm", "hook installation")
            subprocess.run([repo / "scripts/prepush", "--install"], cwd=repo, check=True, timeout=15)
            git("worktree", "add", "-qb", "candidate", worktree)
            entry = worktree / "scripts/prepush"
            entry.write_text('#!/bin/sh\ncat > .prepush-input\nexit 7\n')
            git("commit", "-qam", "reject fixture", cwd=worktree)
            rejected = git("push", "origin", "candidate", cwd=worktree, check=False)
            self.assertNotEqual(rejected.returncode, 0)
            self.assertIn(b"refs/heads/candidate", (worktree / ".prepush-input").read_bytes())
            self.assertFalse((worktree / ".git-hook-input").exists())
            entry.write_text('#!/bin/sh\ncat >> .prepush-input\n')
            (worktree / ".prepush-input").unlink()
            git("commit", "-qam", "accept fixture", cwd=worktree)
            git("push", "origin", "candidate", cwd=worktree)
            self.assertEqual((worktree / ".git-hook-input").read_bytes(), (worktree / ".prepush-input").read_bytes())


if __name__ == "__main__":
    unittest.main()
