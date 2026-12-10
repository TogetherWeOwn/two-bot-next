"""Protected acceptance: every checkpoint binds a structured receipt.

Offline only (stdlib, fake fetches, no network). No implementation source
or diff is used to derive expectations. The combined fix must retain this
file byte-identically; the builder must make these tests pass without
editing it.

Contract: every recorded markdown checkpoint row names the validated
production origin, the checkpoint label, and the expected/observed
revision/build identity inside the single observation cell (one line, six
pipes, existing GO/EXTEND phrases and same-run matching preserved; never
an echo of unvalidated input). A --format {markdown,json} mode (default
markdown) adds a machine receipt: exactly one JSON object with the stable
keys checkpoint, verdict, reason, reason_detail, origin, expected,
observed and next_action. Reasons are stable snake_case ids from the
pinned table; origin/observed are null when nothing was validated. The
watch guide documents the JSON mode with an example.
"""

import contextlib
import io
import json
import re
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cutover_watch_checkpoint as checkpoint

SHA = "0123456789abcdef0123456789abcdef01234567"
OTHER_SHA = "f" * 40
BUILD_ID = "700-1"
STALE_BUILD = "999-1"
PRODUCTION = "https://two-bot-next-production.example.workers.dev"
STAGING = "https://two-bot-next-staging.example.workers.dev"

RECEIPT_KEYS = {"checkpoint", "verdict", "reason", "reason_detail",
                "origin", "expected", "observed", "next_action"}

ROOT = Path(__file__).resolve().parents[1]

def readyz_body(*components, revision=SHA, build_id=BUILD_ID):
    return json.dumps({"components": [list(c) for c in components], "jobs": {},
                       "build_revision": revision, "build_id": build_id}).encode()

READY = (200, readyz_body(("process", "ready"), ("gateway", "ready"),
                          ("database", "ready"), ("token_invalid", "ready")))
PARKED = (503, readyz_body(("process", "ready"), ("gateway", "starting"),
                           ("database", "ready"), ("token_invalid", "ready")))
DB_DOWN = (503, readyz_body(("process", "ready"), ("gateway", "ready"),
                            ("database", "down"), ("token_invalid", "ready")))
UNSTAMPED = (200, readyz_body(("process", "ready"), ("gateway", "ready"),
                              ("database", "ready"), ("token_invalid", "ready"),
                              revision="unknown", build_id="unknown"))

def argv(*extra, sha=SHA, build_id=BUILD_ID, url=PRODUCTION, checkpoint_label="+15m"):
    return ["--checkpoint", checkpoint_label, "--expected-sha", sha,
            "--expected-build-id", build_id, "--production-url", url, *extra]

def section_text(doc_name, heading):
    text = (ROOT / "docs" / doc_name).read_text()
    start = text.index(heading)
    try:
        end = text.index("\n## ", start + len(heading))
    except ValueError:
        end = len(text)
    return text[start:end]

class MarkdownBindingTests(unittest.TestCase):
    def run_markdown(self, response, *extra, **kwargs):
        requested = []

        def fake(url):
            requested.append(url)
            if isinstance(response, Exception):
                raise response
            return response

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = checkpoint.main(argv(*extra, **kwargs), fetch_fn=fake)
        return code, out.getvalue().strip(), requested

    def assert_one_row(self, row, verdict):
        self.assertNotIn("\n", row)
        self.assertEqual(row.count("|"), 6, row)
        self.assertTrue(row.endswith(f"| {verdict} |"), row)

    def test_hostile_fetch_errors_leave_a_clean_row(self):
        """Positive control: only the exception class name reaches the row."""
        marker = "sg%s%s%d" % ("ni", "p", id(object()))
        evil = OSError("conn\n| " + marker + " https://evil.example/x?k=v")
        code, row, _requested = self.run_markdown(evil)
        self.assertEqual(code, 1, row)
        self.assert_one_row(row, "EXTEND")
        self.assertIn("did not respond (OSError)", row)
        self.assertNotIn(marker, row)
        self.assertNotIn("evil.example", row)

class JsonModeTests(unittest.TestCase):
    maxDiff = 4000

    def run_json(self, response, *extra, **kwargs):
        requested = []

        def fake(url):
            requested.append(url)
            if isinstance(response, Exception):
                raise response
            return response

        out = io.StringIO()
        err = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = checkpoint.main(argv("--format", "json", *extra, **kwargs),
                                       fetch_fn=fake)
            except SystemExit as exit_:
                self.fail("--format json must be accepted "
                          f"(exited {exit_.code})")
        return code, out.getvalue().strip(), requested

    def parse_single_receipt(self, text):
        self.assertNotIn("\n", text, "the JSON receipt is exactly one line")
        try:
            receipt = json.loads(text)
        except ValueError:
            self.fail(f"stdout must be one JSON object, got: {text[:200]!r}")
        self.assertIsInstance(receipt, dict)
        self.assertEqual(set(receipt), RECEIPT_KEYS)
        return receipt

    def assert_receipt(self, receipt, *, checkpoint_label, verdict, reason,
                       origin, expected_sha=SHA, expected_build=BUILD_ID, observed):
        self.assertEqual(receipt["checkpoint"], checkpoint_label)
        self.assertEqual(receipt["verdict"], verdict)
        self.assertEqual(receipt["reason"], reason)
        self.assertTrue(re.fullmatch(r"[a-z][a-z_]*", reason or ""),
                        f"reason must be a stable snake_case id, got {reason!r}")
        self.assertIsInstance(receipt["reason_detail"], str)
        self.assertTrue(receipt["reason_detail"].strip(), "reason_detail names the outcome")
        self.assertNotIn("\n", receipt["reason_detail"])
        self.assertEqual(receipt["origin"], origin)
        self.assertEqual(receipt["expected"],
                         {"build_revision": expected_sha, "build_id": expected_build})
        self.assertEqual(receipt["observed"], observed)
        self.assertIsInstance(receipt["next_action"], str)
        self.assertTrue(receipt["next_action"].strip(), "next_action tells the operator what to do")
        self.assertNotIn("\n", receipt["next_action"])

    def observed(self, revision=SHA, build_id=BUILD_ID):
        return {"build_revision": revision, "build_id": build_id}


if __name__ == "__main__":
    unittest.main()
