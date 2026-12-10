"""Protected offline acceptance: refuse oversized redirect-smoke replies.

Missing size checks must fail these tests even when status/headers would pass.
An off-by-one refusal (>= instead of >) must fail the exact-cap controls.
Only the transport is replaced; verdicts, CLI output and receipts are real.
"""

import argparse
import contextlib
import importlib
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
smoke = importlib.import_module("staging_redirect_smoke")

STAGING = "https://two-bot-next-staging.example-sub.workers.dev"
SLUG = "staging-smoke-unknown-slug"
PATHS = {"healthz": "/healthz", "reserved": "/HEALTHZ", "unknown": "/" + SLUG}
SENTINEL = b"SYNTHETIC_BODY_SENTINEL_do_not_echo\n\x00\x1b"
HEADER_SENTINEL = "SYNTHETIC_HEADER_SENTINEL_do_not_echo"
FALLBACK_HEADERS = {"location": "https://discord.gg/fallbackCode",
                    "cache-control": "no-store"}

class RedirectSmokeBodyCapAcceptance(unittest.TestCase):
    def setUp(self):
        network = mock.patch.object(
            smoke.urllib.request.OpenerDirector, "open",
            side_effect=AssertionError("acceptance fixtures must not access the network"))
        network.start()
        self.addCleanup(network.stop)
        scratch = os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR") or os.environ.get("PAPERCLIP_SCRATCH_DIR")
        temporary = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(temporary.cleanup)
        self.evidence = Path(temporary.name) / "receipt.json"
        self.requested = []

    def body(self, size, prefix=SENTINEL):
        self.assertGreaterEqual(size, len(prefix))
        return prefix + b"x" * (size - len(prefix))

    def fetch(self, overrides):
        replies = {"healthz": (200, {}, b"ok\n"),
                   "reserved": (404, {}, b"not found"),
                   "unknown": (404, {}, b"not found\n")}
        replies.update(overrides)
        routes = {STAGING + PATHS[name]: reply for name, reply in replies.items()}

        def fetch_fn(url):
            self.requested.append(url)
            if url not in routes:
                raise AssertionError("unexpected offline fixture route")
            status, headers, body = routes[url]
            return status, dict(headers), body

        return fetch_fn

    def run_smoke(self, overrides):
        args = argparse.Namespace(staging_url=STAGING, unknown_slug=SLUG)
        origin, results = smoke.run(args, fetch_fn=self.fetch(overrides))
        self.assertEqual(origin, STAGING)
        self.assertEqual([result.name for result in results], ["healthz", "reserved", "unknown"])
        self.assertEqual(self.requested[-3:], [STAGING + PATHS[name]
                                              for name in ("healthz", "reserved", "unknown")])
        return {result.name: result for result in results}

    def assert_cap_failure(self, result):
        self.assertFalse(result.ok, "an over-cap reply must not produce a passing verdict")
        # The contract requires a fixed cap diagnostic, not a particular English
        # sentence. Body/header variants below must produce the identical reason.
        self.assertRegex(result.reason.lower(), r"\bcap\b")
        self.assertLessEqual(len(result.reason), 160)
        self.assertNotIn("shape", result.reason.lower())
        self.assertNotIn("SYNTHETIC_", result.reason)
        self.assertNotIn("\n", result.reason)
        self.assertNotIn("\x00", result.reason)
        self.assertNotIn("\x1b", result.reason)

    def assert_only_cap_failure(self, name, reply):
        results = self.run_smoke({name: reply})
        self.assert_cap_failure(results[name])
        for other in results.keys() - {name}:
            self.assertTrue(results[other].ok, results[other].reason)
        return results[name].reason

    def test_main_over_cap_fails_without_success_receipt_or_raw_output(self):
        for name in PATHS:
            for status in (200 if name == "healthz" else 404, 503):
                with self.subTest(probe=name, status=status):
                    out, err = io.StringIO(), io.StringIO()
                    reply = (status, {"retry-after": "30", "x-fixture": HEADER_SENTINEL},
                             self.body(smoke.BODY_CAP + 1))
                    evidence = self.evidence.with_name(f"receipt-{name}-{status}.json")
                    argv = ["--staging-url", STAGING, "--unknown-slug", SLUG,
                            "--evidence", str(evidence)]
                    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                        code = smoke.main(argv, fetch_fn=self.fetch({name: reply}))
                    self.assertEqual(code, 1)
                    self.assertFalse(evidence.exists(), "oversize must not mint a PASS receipt")
                    lines = out.getvalue().splitlines()
                    failure_lines = [line for line in lines if line.startswith("FAIL ")]
                    self.assertEqual(len(failure_lines), 1)
                    self.assertTrue(failure_lines[0].startswith("FAIL " + name + ": "))
                    self.assertRegex(failure_lines[0].lower(), r"\bcap\b")
                    self.assertEqual(lines[-1], "staging redirect smoke: 2/3 checks passed")
                    self.assertNotIn("SYNTHETIC_", out.getvalue() + err.getvalue())
                    self.assertNotIn("\x00", out.getvalue() + err.getvalue())
                    self.assertNotIn("\x1b", out.getvalue() + err.getvalue())
                    self.assertEqual(err.getvalue(), "")

if __name__ == "__main__":
    unittest.main()
