"""A plain staging dispatch may not move staging behind its latest successful source."""

import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from rollback_proof import REPO, ProofError
import staging_plain_pin_guard as guard
from build_identity import REVIEWED_STAGING_TITLE
from staging_qualification import WORKFLOW
from staging_rollout import GateError


class PlainPinGuardTests(unittest.TestCase):
    def git(self, *args):
        return subprocess.check_output(
            ["git", "-C", str(self.repo), "-c", "user.name=F", "-c", "user.email=f@example.com", *args],
            stderr=subprocess.DEVNULL, text=True, timeout=10).strip()

    def commit(self, name):
        (self.repo / name).write_text(name)
        self.git("add", name)
        self.git("commit", "-qm", name)
        return self.git("rev-parse", "HEAD")

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        self.git("init", "-qb", "main")
        self.old, self.mid, self.new = (self.commit(name) for name in ("old", "mid", "new"))

    def run_row(self, head, *, title="deploy-staging", event="workflow_dispatch", **overrides):
        return {"path": f"{WORKFLOW}@refs/heads/main", "event": event, "head_branch": "main", "head_sha": head,
                "repository": {"full_name": REPO}, "head_repository": {"full_name": REPO},
                "status": "completed", "conclusion": "success", "display_title": title} | overrides

    def check(self, source, rows):
        calls = []

        def api(path):
            calls.append(path)
            return {"workflow_runs": rows}

        def git(*args):
            subprocess.run(["git", "-C", str(self.repo), *args], check=True, timeout=10,
                           stderr=subprocess.DEVNULL)

        result = guard.guard(source, api, git)
        self.assertEqual(calls, [guard.LATEST])
        return result

    def test_ordinary_and_equal_pins_pass_even_when_main_moved_on(self):
        self.assertEqual(self.check(self.new, [self.run_row(self.mid)]), self.mid)
        self.assertEqual(self.check(self.mid, [self.run_row(self.mid)]), self.mid)

    def test_missing_successful_history_fails_closed(self):
        with self.assertRaises(GateError):
            self.check(self.old, [])

    def test_reviewed_success_is_compared_by_its_served_source(self):
        row = self.run_row(self.new, title=REVIEWED_STAGING_TITLE + self.mid)
        self.assertEqual(self.check(self.new, [row]), self.mid)
        with self.assertRaises(subprocess.CalledProcessError):
            self.check(self.old, [row])

    def test_a_stale_pin_behind_the_latest_success_is_refused(self):
        with self.assertRaises(subprocess.CalledProcessError):
            self.check(self.old, [self.run_row(self.mid)])

    def test_history_must_be_a_dispatch_run(self):
        with self.assertRaises(ProofError):
            self.check(self.new, [self.run_row(self.mid, event="push")])

    def test_unproved_history_fails_closed(self):
        for label, row in (("foreign path", self.run_row(self.mid, path=".github/workflows/other.yml")),
                           ("not success", self.run_row(self.mid, conclusion="failure")),
                           ("other repo", self.run_row(self.mid, repository={"full_name": "x/y"})),
                           ("bad title source", self.run_row(self.mid, title=REVIEWED_STAGING_TITLE + "main"))):
            with self.subTest(label), self.assertRaises((GateError, ProofError)):
                self.check(self.new, [row])

    def test_invalid_pin_is_refused_before_any_read(self):
        with self.assertRaises(GateError):
            guard.guard("main", lambda path: self.fail("read"), lambda *args: self.fail("git"))

    def test_main_reports_a_stable_refusal_and_exit_codes(self):
        self.assertEqual(guard.main({"SOURCE_SHA": "short", "GITHUB_RUN_ATTEMPT": "1"}), 1)
        reads = []

        def offline(path):
            reads.append(path)
            raise OSError("offline")

        with patch.object(guard, "github", offline):
            self.assertEqual(guard.main({"SOURCE_SHA": self.new, "GITHUB_RUN_ATTEMPT": "1"}), 1)
        self.assertEqual(reads, [guard.LATEST])  # the stub, not the network, was read

    def test_a_rerun_attempt_is_refused_before_any_read(self):
        reads = []
        with patch.object(guard, "github", lambda path: reads.append(path)):
            for attempt in ("2", "", None):
                env = {"SOURCE_SHA": self.new} | ({} if attempt is None else {"GITHUB_RUN_ATTEMPT": attempt})
                self.assertEqual(guard.main(env), 1)
        self.assertEqual(reads, [])


if __name__ == "__main__":
    unittest.main()
