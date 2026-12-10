"""Controls for the inert producing-attempt verifier."""
import importlib
import io
import os
import sys
import unittest
from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime, timezone
from pathlib import Path
from unittest import mock
from urllib.parse import parse_qs, urlsplit

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))

import incident_issue
import production_hold_attempts as attempts
import production_hold_history as reader
from test_production_hold_import_probe import assert_inert_import
from test_production_hold_history import ENV, REPO, FakeGitHub, paged

RUN = "actions/runs/7"
START = "2026-01-01T00:00:00Z"
END = "2026-01-01T01:00:00Z"
MID = "2026-01-01T00:30:00Z"
JOB = "deploy"

def run_row(attempt=1):
    return {"head_branch": "main", "path": attempts.WORKFLOW + "@refs/heads/main",
            "repository": {"full_name": REPO}, "head_repository": {"full_name": REPO},
            "run_attempt": attempt}

def job(**changes):
    row = {"name": JOB, "status": "completed", "conclusion": "success",
           "started_at": START, "completed_at": END}
    row.update(changes)
    return row

class AttemptTests(unittest.TestCase):
    def setUp(self):
        self.gh = FakeGitHub()
        self.calls = []
        self.gh.routes[RUN] = lambda query: run_row()
        self.gh.routes[RUN + "/attempts/1/jobs"] = paged([job()], key="jobs")
        self.history = reader.History(ENV)
        self.patch = mock.patch.object(incident_issue, "_request", side_effect=self.request)
        self.patch.start()
        self.addCleanup(self.patch.stop)

    def request(self, method, path, token, body=None):
        self.calls.append(path.removeprefix(f"/repos/{REPO}/"))
        return self.gh.request(method, path, token, body)

    def verify(self, recorded=MID):
        return attempts.verified_attempt(self.history, 7, recorded, JOB)

    def test_success_and_inclusive_window(self):
        expected = (1, datetime(2026, 1, 1, 1, tzinfo=timezone.utc))
        for stamp in (START, MID, END):
            with self.subTest(stamp=stamp):
                self.assertEqual(self.verify(stamp), expected)
        for stamp in ("2025-12-31T23:59:59Z", "2026-01-01T01:00:01Z"):
            with self.subTest(stamp=stamp):
                self.assertIsNone(self.verify(stamp))

    def test_provenance_and_attempt_rejection_precedes_jobs(self):
        cases = [("head_branch", "other"), ("path", "other"),
                 ("repository", {"full_name": "other"}),
                 ("head_repository", {"full_name": "other"})]
        for field, bad in cases:
            with self.subTest(field=field):
                self.calls.clear()
                row = run_row(); row[field] = bad
                self.gh.routes[RUN] = lambda query, row=row: row
                with self.assertRaisesRegex(incident_issue.IncidentError, "run provenance is malformed"):
                    self.verify("bad-time")
                self.assertEqual(self.calls, [RUN])
                self.gh.routes[RUN] = lambda query: run_row()
                self.assertEqual(self.verify()[0], 1)
        for bad in (None, 0, -1, True, "1"):
            with self.subTest(attempt=bad):
                self.calls.clear()
                self.gh.routes[RUN] = lambda query, bad=bad: run_row(bad)
                with self.assertRaisesRegex(incident_issue.IncidentError, "run attempt is malformed"):
                    self.verify("bad-time")
                self.assertEqual(self.calls, [RUN])
                self.gh.routes[RUN] = lambda query: run_row()
                self.assertEqual(self.verify()[0], 1)

    def test_missing_duplicate_and_non_successful_jobs(self):
        for jobs in ([], [job(), job()], [job(conclusion="skipped")],
                     [job(status="in_progress")], [job(conclusion="failure")],
                     [job(name="other")]):
            with self.subTest(jobs=jobs):
                self.gh.routes[RUN + "/attempts/1/jobs"] = paged(jobs, key="jobs")
                self.assertIsNone(self.verify())
                self.gh.routes[RUN + "/attempts/1/jobs"] = paged([job()], key="jobs")
                self.assertEqual(self.verify()[0], 1)

    def test_skipped_rerun_does_not_hide_earlier_producer(self):
        self.gh.routes[RUN] = lambda query: run_row(2)
        self.gh.routes[RUN + "/attempts/2/jobs"] = paged([job(conclusion="skipped")], key="jobs")
        self.assertEqual(self.verify()[0], 1)
        self.assertEqual([p.split("?")[0] for p in self.calls],
                         [RUN, RUN + "/attempts/2/jobs", RUN + "/attempts/1/jobs"])

    def test_later_success_cannot_certify_earlier_failed_status(self):
        self.gh.routes[RUN] = lambda query: run_row(2)
        self.gh.routes[RUN + "/attempts/2/jobs"] = paged([job(started_at=END,
            completed_at="2026-01-01T02:00:00Z")], key="jobs")
        self.gh.routes[RUN + "/attempts/1/jobs"] = paged([job(conclusion="failure")], key="jobs")
        self.assertIsNone(self.verify())

original = reader.History.get
