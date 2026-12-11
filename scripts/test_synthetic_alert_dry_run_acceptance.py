#!/usr/bin/env python3

import contextlib
import importlib
import io
import json
import os
import sys
import tempfile
import unittest
import urllib.request
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
alert = importlib.import_module("synthetic_alert")

TOKEN = "dry-run-plan-token-not-a-secret"
TOKEN_FRAGMENT = "dry-run-plan-token"

EVIDENCE = {
    "origin": "https://two-bot-next-staging.example.workers.dev",
    "utc": "2026-10-16T00:00:00Z",
    "checks": [
        {"check": "health", "verdict": "pass", "shape": "health 200"},
        {"check": "readyz", "verdict": "fail", "shape": "readyz 503: parked"},
        {"check": "build", "verdict": "pass", "shape": "build_revision abc build_id 1"},
    ],
    "build_revision": "abc123",
    "build_id": "build-1",
    "result": "fail",
}

EXPECTED_WELLFORMED_CONTENT = (
    "two-bot-next ALERT synthetic-user-flow:staging: "
    "readyz failed: readyz 503: parked. "
    "Runbook: https://github.com/TogetherWeOwn/two-bot-next"
    "/blob/main/docs/runbook-observability.md | "
    "build abc123 build-1 (git deadbeef) | "
    "logs https://github.com/TogetherWeOwn/two-bot-next/actions/runs/999"
)

EXPECTED_MISSING_EVIDENCE_CONTENT = (
    "two-bot-next ALERT synthetic-user-flow:staging: "
    "probe failed with no evidence receipt. "
    "Runbook: https://github.com/TogetherWeOwn/two-bot-next"
    "/blob/main/docs/runbook-observability.md | "
    "build unknown unknown (git unknown) | logs link"
)

EXPECTED_RECOVERY_CONTENT = (
    "two-bot-next RECOVERY synthetic-user-flow:prod: "
    "the probe is healthy again. "
    "Runbook: https://github.com/TogetherWeOwn/two-bot-next"
    "/blob/main/docs/runbook-observability.md | "
    "build unknown unknown (git unknown) | logs link"
)

def run_alert(argv, env):
    stdout, stderr = io.StringIO(), io.StringIO()
    with (
        patch.dict(os.environ, env, clear=True),
        contextlib.redirect_stdout(stdout),
        contextlib.redirect_stderr(stderr),
    ):
        try:
            code = alert.main(argv)
        except SystemExit as exited:
            code = exited.code if exited.code is not None else 0
    if code in (None, True):
        return 0, stdout.getvalue(), stderr.getvalue()
    return code, stdout.getvalue(), stderr.getvalue()

@contextlib.contextmanager
def no_network(history=()):
    with (
        patch.object(alert, "previous_probe_outcomes", return_value=list(history)),
        patch.object(alert, "post", side_effect=AssertionError("post() during --dry-run")),
        patch.object(alert, "open_issue_without_incident", return_value=False),
        patch.object(urllib.request, "build_opener",
                     side_effect=AssertionError("network opener during --dry-run")),
        patch.object(urllib.request, "urlopen",
                     side_effect=AssertionError("urlopen during --dry-run")),
    ):
        yield

def base_env(**over):
    env = {
        "GITHUB_TOKEN": TOKEN,
        "RUN_ID": "999",
        "GITHUB_RUN_ID": "999",
        "PROBE_OUTCOME": "failure",
        "FORCE_FAIL": "true",
        "GIT_SHA": "deadbeef",
        "GITHUB_SERVER_URL": "https://github.com",
        "GITHUB_REPOSITORY": "TogetherWeOwn/two-bot-next",
    }
    env.update(over)
    return env

class DryRunPlanTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.evidence = str(Path(tmp.name) / "evidence.json")
        Path(self.evidence).write_text(json.dumps(EVIDENCE))

    def argv(self):
        return ["--env", "staging", "--evidence", self.evidence, "--dry-run"]

class CraftedEvidenceTests(unittest.TestCase):
    def test_control_characters_in_check_names_render_inert(self):
        evil = dict(EVIDENCE, checks=[
            {"check": "readyz\x00\x07\x1b[2J\x7f", "verdict": "fail", "shape": "readyz 503"},
        ])
        content = alert.build_content("staging", evil, "deadbeef", "https://example.invalid/logs/1")
        self.assertTrue(
            all(char.isprintable() for char in content),
            f"alert content must be printable-only, got {content!r}",
        )
        for control in ("\x00", "\x07", "\x1b", "\x7f"):
            self.assertNotIn(control, content)

class WellformedControls(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.evidence = str(Path(tmp.name) / "evidence.json")
        Path(self.evidence).write_text(json.dumps(EVIDENCE))

if __name__ == "__main__":
    unittest.main()
