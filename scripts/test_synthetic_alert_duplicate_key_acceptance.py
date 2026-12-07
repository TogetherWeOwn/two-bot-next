"""Protected offline duplicate-key refusal for the synthetic evidence reader.

Failing-first acceptance for `synthetic_alert.load_evidence`: bare
`json.load` parses duplicate object keys last-wins, so a corrupted evidence
receipt can mask a failing check name in an incident issue. A refused receipt
must exit nonzero without posting; a missing or malformed (non-duplicate)
receipt keeps the existing unknown-build post. Offline only: the issue
post is mocked, no network, no credentials.
"""

import importlib
import io
import json
import os
import sys
import tempfile
import unittest
import urllib.request
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
alert = importlib.import_module("synthetic_alert")

EXPECTED_STDERR = "synthetic_alert: evidence refused: duplicate JSON object key"
# Accepted seam shapes at load_evidence: the wrapped AlertError, or the raw
# hook ValueError when the builder converts it in post_event instead.
EXPECTED_ALERT = "evidence refused: duplicate JSON object key"
EXPECTED_RAW = "duplicate JSON object key"
SENTINEL = "hostile-dupkey-evidence-sentinel"

VALID = {
    "origin": "https://two-bot-next-staging.example.workers.dev",
    "utc": "2026-10-16T00:00:00Z",
    "checks": [
        {"check": "health", "verdict": "pass", "shape": "health 200"},
        {"check": "readyz", "verdict": "fail", "shape": "readyz 503: parked"},
        {"check": "build", "verdict": "pass", "shape": "build ok"},
    ],
    "build_revision": "abc123",
    "build_id": "build-1",
    "result": "fail",
}

def duplicate_bodies():
    conflicting = ('{"origin": "https://example.invalid", "utc": "2026-10-16T00:00:00Z",'
                   ' "checks": [{"check": "health", "verdict": "pass"},'
                   ' {"check": "readyz", "verdict": "fail", "verdict": "pass",'
                   ' "shape": "readyz 503: parked"}],'
                   ' "build_revision": "abc123", "build_id": "build-1", "result": "fail"}')
    reversed_order = conflicting.replace('"verdict": "fail", "verdict": "pass"',
                                         '"verdict": "pass", "verdict": "fail"')
    identical = ('{"origin": "https://example.invalid", "utc": "2026-10-16T00:00:00Z",'
                 ' "checks": [{"check": "readyz", "verdict": "fail"}],'
                 ' "build_revision": "abc123", "build_id": "build-1",'
                 ' "result": "fail", "result": "fail"}')
    nested = ('{"origin": "https://example.invalid", "utc": "2026-10-16T00:00:00Z",'
              ' "checks": [{"check": "readyz", "verdict": "fail",'
              ' "shape": {"text": "one", "text": "two"}}],'
              ' "build_revision": "abc123", "build_id": "build-1", "result": "fail"}')
    hostile = ('{"origin": "https://example.invalid", "utc": "2026-10-16T00:00:00Z",'
               f' "checks": [{{"check": "{SENTINEL}", "verdict": "fail",'
               f' "verdict": "{SENTINEL}", "shape": "{SENTINEL}"}}],'
               f' "{SENTINEL}": "{SENTINEL}", "{SENTINEL}": "{SENTINEL}",'
               ' "build_revision": "abc123", "build_id": "build-1", "result": "fail"}')
    return {"conflicting": conflicting, "reversed": reversed_order,
            "identical": identical, "nested": nested, "hostile": hostile}

class EvidenceDuplicateKeyAcceptanceTests(unittest.TestCase):
    def setUp(self):
        guard = mock.patch.object(urllib.request, "build_opener",
                                  side_effect=AssertionError(
                                      "offline acceptance must not post"))
        guard.start()
        self.addCleanup(guard.stop)
        tmp = tempfile.TemporaryDirectory(
            dir=os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR")
            or os.environ.get("PAPERCLIP_SCRATCH_DIR"))
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.counter = 0

    def write_body(self, body):
        self.counter += 1
        path = self.dir / f"evidence-{self.counter}.json"
        path.write_text(body, encoding="utf-8")
        return str(path)

    def base_env(self):
        return {"RUN_ID": "999",
                "GITHUB_RUN_ID": "999", "GITHUB_TOKEN": "test-token",
                "PROBE_OUTCOME": "failure", "FORCE_FAIL": "false",
                "GIT_SHA": "deadbeef", "GITHUB_SERVER_URL": "https://github.com",
                "GITHUB_REPOSITORY": "TogetherWeOwn/two-bot-next"}

    def expect_load_refusal(self, body):
        path = self.write_body(body)
        try:
            result = alert.load_evidence(path)
        except alert.AlertError as error:
            self.assertEqual(str(error), EXPECTED_ALERT)
            return
        except ValueError as error:
            self.assertEqual(str(error), EXPECTED_RAW)
            return
        except Exception as error:
            self.fail(f"expected a fixed-vocabulary refusal, got {type(error).__name__}")
        if result is None:
            self.fail("duplicate keys must raise, not read as missing evidence (None)")
        self.fail(f"duplicate keys must raise, not parse last-wins: {result!r}")

    def run_post_event(self, body):
        path = self.write_body(body)
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err), \
                mock.patch.dict(os.environ, self.base_env(), clear=True), \
                mock.patch.object(alert, "post") as post:
            code = alert.post_event(self.base_env(), "staging", path, "alert")
        return code, post, out.getvalue(), err.getvalue()

    def test_load_evidence_refuses_conflicting_verdicts_both_orders(self):
        bodies = duplicate_bodies()
        for family in ("conflicting", "reversed"):
            with self.subTest(family=family):
                self.expect_load_refusal(bodies[family])

if __name__ == "__main__":
    unittest.main()
