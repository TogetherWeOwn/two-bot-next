"""Acceptance fixtures: the passive probe validates build identity shape.

Offline only (stdlib, fake fetches, no network). The canonical identity
contract is the one the deploy gates already use (scripts/production_deploy.py
and docs/production-deploy.md, "build identity"):

  build_revision  a 40-character lowercase hex commit, or the documented
                  unstamped marker "unknown" (crates/bot/src/server.rs:
                  option_env!("BOT_BUILD_REVISION").unwrap_or("unknown")).
  build_id        "<run id>-<attempt>", digits-digits with each part at most
                  20 digits, or the same unstamped marker "unknown".
                  The unstamped representation is the pair: both fields
                  "unknown". One stamped and one unstamped field is not a
                  documented form.

Anything else a readiness response carries in those fields is remote,
untrusted text: the build check must FAIL with a fixed diagnostic and the
value must never reach stdout, stderr, a Result reason, or the JSON receipt.
The independent readyz health classification must not change.
"""

import importlib
import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
probe = importlib.import_module("prod_passive_probe")

PROD = "https://two-bot-next.example-sub.workers.dev"
SHA = "0123456789abcdef0123456789abcdef01234567"
BUILD_ID = "37512552064-1"

# Assembled at runtime so no credential-shaped literal sits in the source.
CREDENTIAL_URL = "".join(
    ("https://", "fixture-user", ":", "synthetic-fixture-secret",
     "@evil.example", "/collect?x=1"))
CREDENTIAL_FRAGMENT = "synthetic-fixture-secret"

def components(*pairs):
    return [[name, status] for name, status in pairs]

def body(value, status=200):
    return status, {}, json.dumps(value).encode()

def ready(revision=SHA, build_id=BUILD_ID):
    return {
        "components": components(("process", "ready"), ("gateway", "ready"),
                                 ("database", "ready"), ("token_invalid", "ready")),
        "jobs": {},
        "build_revision": revision,
        "build_id": build_id,
    }

class BuildIdentityAcceptanceTests(unittest.TestCase):
    def setUp(self):
        # Any real HTTP is a test failure: the probe only gets fake fetches here.
        guard = mock.patch.object(probe.urllib.request.OpenerDirector, "open",
                                  side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        self.requested = []
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.evidence = str(Path(tmp.name) / "evidence.json")

    def fetch(self, routes):
        def fake(url):
            self.requested.append(url)
            if url not in routes:
                raise AssertionError(f"unexpected offline fixture route: {url}")
            return routes[url]
        return fake

    def drive(self, report, status=200):
        """Run the CLI against one ready report; capture stdout, stderr, receipt."""
        routes = {PROD + "/health": body({"status": "ok"}),
                  PROD + "/readyz": body(report, status=status)}
        out, err = io.StringIO(), io.StringIO()
        argv = ["--prod-url", PROD, "--evidence", self.evidence]
        with mock.patch.dict(os.environ, {}, clear=True), \
                redirect_stdout(out), redirect_stderr(err):
            code = probe.main(argv, fetch_fn=self.fetch(routes))
        receipt_text = Path(self.evidence).read_text()
        return code, out.getvalue(), err.getvalue(), receipt_text, json.loads(receipt_text)

    def verdicts(self, receipt):
        return {check["check"]: check["verdict"] for check in receipt["checks"]}

    def assert_rejected_without_echo(self, report, *sentinels, status=200):
        code, out, err, receipt_text, receipt = self.drive(report, status=status)
        self.assertEqual(code, 1)
        self.assertIn("PASS health", out)
        self.assertIn("FAIL build", out)
        self.assertEqual(self.verdicts(receipt)["build"], "fail")
        self.assertEqual(receipt["result"], "fail")
        for sentinel in sentinels:
            self.assertNotIn(sentinel, out)
            self.assertNotIn(sentinel, err)
            self.assertNotIn(sentinel, receipt_text)
        # The probe stays passive: exactly the two documented GET routes.
        self.assertEqual(self.requested, [PROD + "/health", PROD + "/readyz"])
        return out, receipt

    # -- controls: canonical identities keep passing -------------------------

    # -- malformed identity: build fails, readyz classification unchanged ----

    def test_arbitrary_printable_revision_fails_build_without_echo(self):
        sentinel = "noncanonical-printable-sentinel"
        out, receipt = self.assert_rejected_without_echo(ready(sentinel), sentinel)
        self.assertIn("PASS readyz", out)
        self.assertEqual(self.verdicts(receipt)["readyz"], "pass")
        self.assertIsNone(receipt.get("build_revision"))

    def test_credential_shaped_url_revision_never_reaches_evidence(self):
        self.assert_rejected_without_echo(
            ready(CREDENTIAL_URL), CREDENTIAL_URL, CREDENTIAL_FRAGMENT)

    # -- seams below the CLI: reasons and the receipt shape itself -----------

if __name__ == "__main__":
    unittest.main()
