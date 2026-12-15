from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime, timedelta, timezone
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import yaml

import deletion_status as status
from rollback_proof import REPO

ROOT = Path(__file__).resolve().parents[1]
SHA = "a" * 40
STEP = next(step for step in yaml.safe_load((ROOT / status.WORKFLOW).read_text())["jobs"]["read"]["steps"]
            if step["name"] == "Read and seal the counts")


def report(pending=35, age=4201, as_of=None, **changes):
    as_of = as_of or datetime.now(timezone.utc)
    return {
        "report": "deletion-status", "target": "production", "source_sha": SHA,
        "as_of": as_of.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "member_deletions": {"pending": pending, "oldest_age_minutes": age},
        "guild_purges": {"pending": 0, "oldest_age_minutes": None},
        "level_role_choices": {"state": "unknown", "rows": 0}, **changes,
    }


class Remote:
    """GitHub, with the workflow's own seal step run over a stub plan runner."""

    def __init__(self, body, runner_exit=0):
        self.body, self.runner_exit = body, runner_exit
        self.public = b""
        self.sealed = None

    def gh(self, path, *, body=None):
        assert path == f"repos/{REPO}/actions/workflows/deletion-status.yml/dispatches", path
        assert body["ref"] == "main"
        with tempfile.TemporaryDirectory() as directory:
            runner = Path(directory, "target/debug/staging-migrate")
            runner.parent.mkdir(parents=True)
            Path(directory, "report.json").write_text(json.dumps(self.body))
            runner.write_text(f"#!/bin/sh\ncat report.json\nexit {self.runner_exit}\n")
            runner.chmod(0o755)
            done = subprocess.run(
                ["bash", "-c", STEP["run"]], cwd=directory, capture_output=True, timeout=60,
                env={"PATH": os.environ["PATH"], "TARGET": body["inputs"]["target"], "GITHUB_SHA": SHA,
                     "RECIPIENT": body["inputs"]["recipient"], "HOST": "h", "DATABASE": "d", "BRANCH_ID": "b"})
            self.public = done.stdout + done.stderr
            self.conclusion = "failure" if done.returncode else "success"
            output = Path(directory, "deletion-status.cms")
            self.sealed = output.read_bytes() if output.exists() else None
        return {"workflow_run_id": 7}

    def read(self, path, *, binary=False, sleep=None):
        if binary:
            archive = io.BytesIO()
            with zipfile.ZipFile(archive, "w") as bundle:
                bundle.writestr("deletion-status.cms", self.sealed)
            return archive.getvalue()
        if path.endswith("/artifacts"):
            return {"artifacts": [{"id": 9, "name": "deletion-status"}]}
        return {"id": 7, "run_attempt": 1, "status": "completed", "conclusion": self.conclusion,
                "path": status.WORKFLOW, "event": "workflow_dispatch", "head_branch": "main", "head_sha": SHA,
                "repository": {"full_name": REPO}, "head_repository": {"full_name": REPO}}


def run(remote):
    out = io.StringIO()
    with patch.object(status, "gh", remote.gh), patch.object(status, "read", remote.read), \
            patch.object(status.time, "sleep"), patch.object(status, "POLL", 0), \
            redirect_stdout(out), redirect_stderr(io.StringIO()):
        code = status.main(["production"])
    return code, json.loads(out.getvalue())


class DeletionStatusTest(unittest.TestCase):
    def test_counts_reach_only_the_caller(self):
        sizes = set()
        for pending, age in ((35, 4201), (0, None), (123456, 9999999)):
            remote = Remote(report(pending, age))
            code, shown = run(remote)
            self.assertEqual((code, shown), (0, remote.body))
            self.assertEqual(remote.public, b"")
            self.assertNotIn(b"pending", remote.sealed)
            sizes.add(len(remote.sealed))
        self.assertLessEqual(max(sizes) - min(sizes), 4, "the public size must not follow the counts")

    def test_anything_but_a_fresh_matching_reading_shows_no_counts(self):
        now = datetime.now(timezone.utc)
        cases = {
            "failed read": (Remote(report(), runner_exit=1), "unavailable"),
            "old reading": (Remote(report(as_of=now - timedelta(minutes=11))), "stale"),
            "future reading": (Remote(report(as_of=now + timedelta(minutes=5))), "unavailable"),
            "other database": (Remote(report(target="staging")), "unavailable"),
            "other source": (Remote(report(source_sha="b" * 40)), "unavailable"),
            "pending without an age": (Remote(report(35, None)), "unavailable"),
            "missing queue": (Remote(report(member_deletions=None)), "unavailable"),
            "empty table claimed safe": (
                Remote(report(level_role_choices={"state": "none_made", "rows": 0})), "unavailable"),
        }
        for name, (remote, state) in cases.items():
            with self.subTest(name):
                code, shown = run(remote)
                self.assertEqual((code, shown["state"]), (1, state))
                self.assertEqual(set(shown), {"report", "target", "state", "reason"})


if __name__ == "__main__":
    unittest.main()
