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
TAG = "production-20261228-180000"
WORKFLOW = yaml.safe_load((ROOT / status.WORKFLOW).read_text())
# YAML 1.1 reads the key `on` as true.
REPORT_INPUT = WORKFLOW[True]["workflow_dispatch"]["inputs"]["report"]
STEP = next(step for step in WORKFLOW["jobs"]["read"]["steps"]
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


def census(eligible=7, **changes):
    row = {"total": 2 * eligible, "eligible": eligible, "unreadable": 0}
    return {
        "report": "community-facts", "target": "production", "source_sha": SHA,
        "as_of": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "v12_effective_at": "2026-12-02T10:21:42Z", "provisional": ["event_attended"],
        "classes": {name: dict(row) for name in status.CLASSES}, **changes,
    }


class Remote:
    """GitHub, with the workflow's own seal step run over a stub plan runner."""

    def __init__(self, body, runner_exit=0, tags: tuple[str, ...] = (TAG,)):
        self.body, self.runner_exit, self.tags = body, runner_exit, tags
        self.ref = None
        self.public = b""
        self.sealed = None

    def gh(self, path, *, body):
        if path == "graphql":
            assert 'query: "production-"' in body["query"], body
            return {"data": {"repository": {"refs": {"nodes": [{"name": name} for name in self.tags]}}}}
        assert path == f"repos/{REPO}/actions/workflows/deletion-status.yml/dispatches", path
        self.ref = body["ref"]
        self.inputs = body["inputs"]
        with tempfile.TemporaryDirectory() as directory:
            runner = Path(directory, "target/debug/staging-migrate")
            runner.parent.mkdir(parents=True)
            Path(directory, "report.json").write_text(json.dumps(self.body))
            runner.write_text(f'#!/bin/sh\necho "$*" > args\ncat report.json\nexit {self.runner_exit}\n')
            runner.chmod(0o755)
            done = subprocess.run(
                ["bash", "-c", STEP["run"]], cwd=directory, capture_output=True, timeout=60,
                env={"PATH": os.environ["PATH"], "TARGET": body["inputs"]["target"],
                     "REPORT": body["inputs"].get("report", REPORT_INPUT["default"]), "GITHUB_SHA": SHA,
                     "RECIPIENT": body["inputs"]["recipient"], "HOST": "h", "DATABASE": "d", "BRANCH_ID": "b"})
            self.args = Path(directory, "args").read_text()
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
                "path": status.WORKFLOW, "event": "workflow_dispatch", "head_branch": self.ref, "head_sha": SHA,
                "repository": {"full_name": REPO}, "head_repository": {"full_name": REPO}}


def run(remote, *args, target="production"):
    out = io.StringIO()
    with patch.object(status, "gh", remote.gh), patch.object(status, "read", remote.read), \
            patch.object(status.time, "sleep"), patch.object(status, "POLL", 0), \
            redirect_stdout(out), redirect_stderr(io.StringIO()):
        code = status.main([target, *args])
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
            # A checkout from before the second report sends exactly these inputs.
            self.assertEqual(set(remote.inputs), {"target", "recipient"})
            self.assertIn("--deletion-status --source-sha", remote.args)
            sizes.add(len(remote.sealed))
        for eligible in (0, 7, (2**63 - 1) // 2):
            remote = Remote(census(eligible))
            code, shown = run(remote, "--report", "community-facts")
            self.assertEqual((code, shown), (0, remote.body))
            self.assertEqual(remote.public, b"")
            self.assertNotIn(b"eligible", remote.sealed)
            self.assertIn("--community-facts --source-sha", remote.args)
            sizes.add(len(remote.sealed))
        self.assertLessEqual(max(sizes) - min(sizes), 4, "the public size must not follow the counts")

    def test_production_is_read_from_the_newest_production_tag_and_staging_from_main(self):
        for target, ref in (("production", TAG), ("staging", "main")):
            with self.subTest(target):
                remote = Remote(report(target=target))
                self.assertEqual(run(remote, target=target)[0], 0)
                self.assertEqual(remote.ref, ref)
        for tags in ((), ("preproduction-1",)):
            with self.subTest(tags=tags):
                remote = Remote(report(), tags=tags)
                self.assertEqual(run(remote)[1]["reason"], "no_production_tag")
                self.assertIsNone(remote.ref, "a run started without a tag")

    def test_malformed_production_tag_response_is_unavailable(self) -> None:
        cases: tuple[object, ...] = (None, [dict[str, object]()], [{"name": 42}], ["production-wrong-shape"])
        for nodes in cases:
            answer = {"data": {"repository": {"refs": {"nodes": nodes}}}}
            with self.subTest(nodes=nodes), patch.object(status, "gh", return_value=answer):
                with self.assertRaisesRegex(status.ProofError, "^no_production_tag$"):
                    status.dispatch_ref("production")

    def test_the_workflow_offers_only_the_two_fixed_reports(self):
        self.assertEqual((REPORT_INPUT["type"], REPORT_INPUT["options"], REPORT_INPUT["default"]),
                         ("choice", [status.NAME, status.CENSUS], status.NAME))

    def test_anything_but_a_fresh_matching_census_shows_no_counts(self):
        old = (datetime.now(timezone.utc) - timedelta(minutes=11)).strftime("%Y-%m-%dT%H:%M:%SZ")
        classes = census()["classes"]
        cases = {
            "failed read": (Remote(census(), runner_exit=1), "unavailable"),
            "old reading": (Remote(census(as_of=old)), "stale"),
            "other database": (Remote(census(target="staging")), "unavailable"),
            "other source": (Remote(census(source_sha="b" * 40)), "unavailable"),
            "earlier v12 date": (Remote(census(v12_effective_at="2026-12-01T10:21:42Z")), "unavailable"),
            "no v12 date": (Remote(census(v12_effective_at=None)), "unavailable"),
            "missing class": (Remote(census(classes={"member_joined": classes["member_joined"]})), "unavailable"),
            "more eligible than rows": (Remote(census(classes={
                **classes, "member_joined": {"total": 1, "eligible": 2, "unreadable": 0}})), "unavailable"),
            "check-ins shown as settled": (Remote(census(provisional=[])), "unavailable"),
            "the other report": (Remote(report()), "unavailable"),
        }
        for name, (remote, state) in cases.items():
            with self.subTest(name):
                code, shown = run(remote, "--report", "community-facts")
                self.assertEqual((code, shown["report"], shown["state"]), (1, "community-facts", state))
                self.assertEqual(set(shown), {"report", "target", "state", "reason"})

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
