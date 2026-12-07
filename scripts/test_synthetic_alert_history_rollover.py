"""Acceptance fixtures: incident delivery must survive history rollover.

A long outage outlives any fixed history window. These offline fixtures
drive the public seams (`synthetic_alert.decide_event`,
`synthetic_alert_history.previous_probe_outcomes` / `transition`) against a
mock paginated GitHub API shaped like the real one: the runs list is
newest-first, pages are selected with `page`/`per_page`, and `per_page` is
capped at 100 exactly as GitHub caps it. Stdlib only, no network access.

Chronological sample shorthand below: each prior scheduled run is a
``(probe_conclusion, alert_post_conclusion)`` pair, oldest first. The
opening alert of an incident is decided on the second consecutive failure,
so a delivered opening alert reads ``("failure", "success")`` at the second
failure and ``("failure", "skipped")`` (post step never ran) after that.
"""

import importlib
import re
import sys
import unittest
import urllib.parse
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
alert = importlib.import_module("synthetic_alert")
history = importlib.import_module("synthetic_alert_history")

ENV_NAME = "staging"
BASE_ID = 10_000

def delivered_outage(failures):
    """Chronological samples for one outage whose opening alert delivered."""
    samples = [("failure", "skipped"), ("failure", "success")]
    samples += [("failure", "skipped")] * (failures - 2)
    return samples

class FakeGitHub:
    """Paginated stand-in for the two GitHub reads history reconstruction uses."""

    def __init__(self, samples, extra_runs=(), fail_page=None, fail_first=False,
                 legacy_runs=0):
        # samples: chronological (probe, alert_step) pairs, oldest first.
        # extra_runs: chronological dicts merged in by position via run_number
        # offsets is overkill; extras are appended as the newest runs instead
        # (dispatch/cancelled noise is position-independent for these tests).
        self.samples = {}
        self.runs = []
        for index, (probe, delivery) in enumerate(samples):
            run_id = BASE_ID + index
            self.samples[run_id] = (probe, delivery)
            self.runs.append({"id": run_id, "run_number": index + 1,
                              "event": "schedule"})
        for offset, extra in enumerate(extra_runs):
            run_id = BASE_ID + len(samples) + offset
            self.samples[run_id] = extra.get("sample", ("skipped", "skipped"))
            self.runs.append({"id": run_id,
                              "run_number": len(samples) + offset + 1,
                              "event": extra.get("event", "schedule")})
        self.current_id = BASE_ID + len(self.runs) + 1
        self.runs.append({"id": self.current_id,
                          "run_number": len(self.runs) + 1, "event": "schedule"})
        self.fail_page = fail_page
        self.fail_first = fail_first
        # The oldest legacy_runs samples carry the pre-issue Discord step name.
        self.legacy_ids = set(range(BASE_ID, BASE_ID + legacy_runs))
        self.runs_calls = 0
        self.jobs_calls = 0

    def __call__(self, path, _token):
        parsed = urllib.parse.urlparse(path)
        query = urllib.parse.parse_qs(parsed.query)
        if "/actions/workflows/" in parsed.path:
            self.runs_calls += 1
            if self.fail_first:
                raise history.HistoryError("history unavailable")
            page = int(query.get("page", ["1"])[0])
            if self.fail_page is not None and page >= self.fail_page:
                raise history.HistoryError("history unavailable")
            # GitHub defaults per_page to 30 and caps it at 100.
            per_page = min(int(query.get("per_page", ["30"])[0]), 100)
            newest_first = sorted(self.runs, key=lambda run: run["run_number"],
                                  reverse=True)
            start = (page - 1) * per_page
            return {"total_count": len(newest_first),
                    "workflow_runs": newest_first[start:start + per_page]}
        match = re.search(r"/actions/runs/(\d+)/jobs", parsed.path)
        if match:
            self.jobs_calls += 1
            probe, delivery = self.samples.get(int(match.group(1)),
                                               ("skipped", "skipped"))
            return {"jobs": [{
                "name": history.JOB_NAMES[ENV_NAME],
                "steps": [
                    {"name": history.PROBE_STEPS[ENV_NAME], "conclusion": probe},
                    {"name": history.DECIDE_STEPS[ENV_NAME],
                     "conclusion": "success"},
                    {"name": (history.LEGACY_ALERT_STEP
                              if int(match.group(1)) in self.legacy_ids
                              else history.ALERT_STEPS[ENV_NAME]),
                     "conclusion": delivery},
                ],
            }]}
        raise AssertionError(f"unexpected history read: {path}")

    def env(self, current):
        return {"GITHUB_TOKEN": "test-token", "GITHUB_REPOSITORY": "owner/repo",
                "GITHUB_RUN_ID": str(self.current_id),
                "PROBE_OUTCOME": current, "FORCE_FAIL": "false"}

class RolloverAcceptanceTests(unittest.TestCase):
    def setUp(self):
        guard = mock.patch("urllib.request.urlopen",
                           side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)

    def decide(self, fake, current):
        with mock.patch.object(history, "_get", side_effect=fake):
            return alert.decide_event(fake.env(current), ENV_NAME)

    # -- the reproduced defect: one delivered outage, window rolls over --

    def test_fourteen_failures_no_duplicate_alert_and_recovery_on_green(self):
        fake = FakeGitHub([("success", "skipped")] + delivered_outage(14))
        self.assertIsNone(self.decide(fake, "failure"),
                          "15th failure of an already-alerted outage must not re-alert")
        self.assertEqual(self.decide(fake, "success"), "recovery",
                         "first healthy sample owes the recovery, not an alert")

    # -- delivery evidence at both ends of the retained window --

    # -- delivery failure / retry across the window --

    # -- skipped / cancelled / no-op steps cannot move state --

    # -- incomplete / unknown history: fail open, never invent state --

    # -- reconstruction is bounded, not an unbounded scan --

    # -- a recovered incident stays recovered across the window --

if __name__ == "__main__":
    unittest.main()
