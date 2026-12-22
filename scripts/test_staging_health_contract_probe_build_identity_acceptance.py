import io
import json
import os
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

import staging_health_contract_probe as probe

STAGING = "https://two-bot-next-staging.example-sub.workers.dev"
SHA = "0123456789abcdef0123456789abcdef01234567"
OTHER_SHA = "fedcba9876543210fedcba9876543210fedcba98"
BUILD_ID = "37512552064-1"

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

def with_field(field, value):
    report = ready()
    report[field] = value
    return report

class StagingBuildIdentityAcceptanceTests(unittest.TestCase):
    def setUp(self):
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

    def reset(self):
        self.requested = []
        Path(self.evidence).unlink(missing_ok=True)

    def drive(self, report, *extra, status=200, env=None, raw_readyz=None):
        routes = {STAGING + "/health": body({"status": "ok"}),
                  STAGING + "/readyz": (raw_readyz if raw_readyz is not None
                                        else body(report, status=status))}
        out, err = io.StringIO(), io.StringIO()
        argv = ["--staging-url", STAGING, "--evidence", self.evidence, *extra]
        with mock.patch.dict(os.environ, env or {}, clear=True), \
                redirect_stdout(out), redirect_stderr(err):
            try:
                code = probe.main(argv, fetch_fn=self.fetch(routes))
            except SystemExit as exit_:
                code = exit_.code if isinstance(exit_.code, int) else 1
        receipt_text = (Path(self.evidence).read_text()
                        if Path(self.evidence).exists() else None)
        receipt = json.loads(receipt_text) if receipt_text is not None else None
        return code, out.getvalue(), err.getvalue(), receipt_text, receipt

    def verdicts(self, receipt):
        return {check["check"]: check["verdict"] for check in receipt["checks"]}

    def assert_rejected_without_echo(self, report, *sentinels, status=200, extra=()):
        code, out, err, receipt_text, receipt = self.drive(report, status=status,
                                                           *extra)
        self.assertEqual(code, 1)
        self.assertIn("PASS health", out)
        self.assertIn("FAIL build", out)
        self.assertIsNotNone(receipt, "a failed build check still writes a receipt")
        self.assertEqual(self.verdicts(receipt)["build"], "fail")
        self.assertEqual(receipt["result"], "fail")
        self.assertIsNone(receipt.get("build_revision"))
        self.assertIsNone(receipt.get("build_id"))
        for sentinel in sentinels:
            if not sentinel or len(sentinel) < 8:
                continue
            self.assertNotIn(sentinel, out)
            self.assertNotIn(sentinel, err)
            self.assertNotIn(sentinel, receipt_text)
        self.assertEqual(self.requested, [STAGING + "/health", STAGING + "/readyz"])
        return out, receipt

    def test_unstamped_pair_never_matches_a_supplied_pin(self):
        code, out, _, _, receipt = self.drive(ready("unknown", "unknown"),
                                              "--expected-sha", SHA)
        self.assertEqual(code, 1)
        self.assertIn("PASS readyz", out)
        self.assertIn("FAIL build", out)
        self.assertNotIn("matches the expected SHA", out)
        self.assertEqual(receipt["build_revision"], "unknown")
        self.assertEqual(receipt["build_id"], "unknown")
        self.assertEqual(receipt["expected_sha"], SHA)
        self.assertEqual(self.verdicts(receipt)["build"], "fail")
        self.assertEqual(receipt["result"], "fail")

    def test_arbitrary_printable_revision_fails_build_without_echo(self):
        sentinel = "noncanonical-printable-sentinel"
        out, receipt = self.assert_rejected_without_echo(ready(sentinel), sentinel)
        self.assertIn("PASS readyz", out)
        self.assertEqual(self.verdicts(receipt)["readyz"], "pass")

    def test_credential_shaped_identity_never_reaches_output_or_evidence(self):
        for field in ("build_revision", "build_id"):
            with self.subTest(field=field):
                self.reset()
                self.assert_rejected_without_echo(
                    with_field(field, CREDENTIAL_URL),
                    CREDENTIAL_URL, CREDENTIAL_FRAGMENT)

    def test_control_and_non_ascii_identity_fails_build_without_echo(self):
        for field, value, fragment in (
                ("build_revision", "abc\nPASS health: forged-sentinel", "forged-sentinel"),
                ("build_revision", "rev\tforged-sentinel", "forged-sentinel"),
                ("build_revision", "日本語forged-sentinel", "forged-sentinel"),
                ("build_revision", "\x1b[31mforged-sentinel", "forged-sentinel"),
                ("build_id", "1\n-1 forged-sentinel", "forged-sentinel")):
            with self.subTest(field=field, value=value[:16]):
                self.reset()
                self.assert_rejected_without_echo(with_field(field, value), fragment)

    def test_malformed_remote_identity_never_matches_the_same_pin_text(self):
        sentinel = "noncanonical-printable-sentinel"
        self.assert_rejected_without_echo(ready(sentinel), sentinel,
                                          extra=("--expected-sha", SHA))

    def assert_pin_refused(self, pin, *extra, env=None):
        code, out, err, receipt_text, receipt = self.drive(ready(), *extra, env=env)
        self.assertEqual(code, 2, f"malformed pin must refuse like the origin fence: {out} {err}")
        self.assertEqual(self.requested, [], "no request may follow a malformed pin")
        self.assertIsNone(receipt_text, "no evidence may be written on a pin refusal")
        self.assertIsNone(receipt)
        fragment = pin.strip()
        if fragment and len(fragment) >= 8:
            self.assertNotIn(fragment, out)
            self.assertNotIn(fragment, err)
            self.assertNotIn(CREDENTIAL_FRAGMENT, out + err)

    def test_malformed_cli_pins_refuse_before_any_request(self):
        for pin in ("abc123",
                    "deadbeef",
                    "0123456789abcdef0123456789abcdef0123456",
                    "0123456789abcdef0123456789abcdef012345678",
                    "0123456789ABCDEF0123456789ABCDEF01234567",
                    "ghij" * 10,
                    "unknown",
                    " " + SHA,
                    "malformed-pin-sentinel",
                    CREDENTIAL_URL,
                    "a" * 5000):
            with self.subTest(pin=pin[:24]):
                self.reset()
                self.assert_pin_refused(pin, "--expected-sha", pin)

if __name__ == "__main__":
    unittest.main()
