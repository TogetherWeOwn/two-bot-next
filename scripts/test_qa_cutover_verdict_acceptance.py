"""Protected acceptance for bounded, redacted cutover probe verdicts.

Run with stdlib unittest; all HTTP is replaced below the real grading boundary.
No sockets, databases, credentials, implementation diffs or source-text pins.
The paired implementation must retain this file unchanged. See the adjacent
JSON manifest for the handoff and the deliberately small machine contract.
"""

import contextlib
import importlib
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
import urllib.request
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
probe = importlib.import_module("qa_cutover_probes")

ORIGIN = "https://probe.example"
SHA = "0123456789abcdef0123456789abcdef01234567"
BUILD_ID = "700-1"
CHECK_IDS = {"liveness", "readiness-shape", "gateway-state", "jobs-map", "fence-watch"}
SENTINEL = "REMOTE_SENTINEL_cutover_do_not_print"
# Synthetic only, constructed to exercise token-shaped diagnostic input.
TOKEN = "ghp_" + "Q" * 36
NOW = 1_800_000_000
OUTPUT_BOUND = 16_384

def ready_payload():
    return {
        "components": [["process", "ready"], ["gateway", "ready"],
                       ["database", "ready"], ["token_invalid", "ready"]],
        "jobs": {"counter": {"parked": False, "running": True,
                             "last_success": NOW * 1000,
                             "consecutive_failures": 0,
                             "last_error_class": None}},
        "build_revision": SHA,
        "build_id": BUILD_ID,
    }

def reply(payload, status=200):
    return status, json.dumps(payload).encode()

class CutoverVerdictAcceptance(unittest.TestCase):
    """Breaks caught: reflection, unbounded parsing, and false attestation."""

    def invoke(self, mapping=None, *flags, origin=ORIGIN):
        answers = {"/health": reply({"status": "ok"}),
                   "/readyz": reply(ready_payload())}
        if mapping:
            answers.update(mapping)
        calls = []

        def fetch(url):
            calls.append(url)
            for route, answer in answers.items():
                if url.endswith(route):
                    return answer
            self.fail("probe attempted an unexpected route")

        out, err = io.StringIO(), io.StringIO()
        # Guard against accidental real HTTP, including a regression ignoring
        # fetch_fn. Environment credential/origin fallbacks are not test inputs.
        with mock.patch.dict(os.environ, {}, clear=True), \
                mock.patch("socket.socket", side_effect=AssertionError("network forbidden")), \
                mock.patch.object(probe.time, "time", return_value=NOW), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = probe.main(["--base-url", origin, *flags], fetch_fn=fetch)
            except (Exception, SystemExit) as exc:
                self.fail(f"probe escaped verdict path: {type(exc).__name__}")
        self.assertIs(type(code), int)
        combined = out.getvalue() + err.getvalue()
        self.assertLessEqual(len(combined.encode()), OUTPUT_BOUND)
        self.assertNotIn("Traceback", combined)
        return code, out.getvalue(), err.getvalue(), calls

    def assert_redacted(self, output, *extra):
        for value in (SENTINEL, SENTINEL[:16], TOKEN, TOKEN[:12], *extra):
            self.assertTrue(value not in output, "remote input (or its truncated prefix) reached diagnostics")
        self.assertNotIn("\\u001b", output)
        self.assertNotIn("\\u0000", output)
        self.assertFalse(any(ord(char) < 32 and char not in "\n\t" for char in output))

    def machine(self, mapping=None, *flags, origin=ORIGIN):
        code, out, err, calls = self.invoke(mapping, "--json", *flags, origin=origin)
        self.assertEqual(err, "", "machine results must be one JSON document on stdout")
        try:
            report = json.loads(out)
        except (ValueError, RecursionError):
            self.fail("--json did not return a complete JSON verdict")
        self.assertIsInstance(report, dict)
        self.assertIn(report.get("verdict"), ("PASS", "FAIL"))
        self.assertEqual(code, 0 if report["verdict"] == "PASS" else 1)
        self.assertIsInstance(report.get("next_action"), str)
        self.assertTrue(report["next_action"].strip())
        self.assertLessEqual(len(report["next_action"]), 256)
        checks = report.get("checks")
        self.assertIsInstance(checks, list)
        self.assertTrue(checks)
        ids = []
        for check in checks:
            self.assertIsInstance(check, dict)
            ids.append(check.get("id"))
            self.assertRegex(check["id"], r"^[a-z][a-z0-9-]{0,63}$")
            self.assertIn(check.get("verdict"), ("PASS", "FAIL"))
            self.assertIsInstance(check.get("code"), str)
            self.assertRegex(check["code"], r"^[a-z][a-z0-9_-]{0,63}$")
            self.assertIsInstance(check.get("next_action"), str)
            self.assertTrue(check["next_action"].strip())
            self.assertLessEqual(len(check["next_action"]), 256)
        self.assertEqual(len(ids), len(set(ids)), "stable IDs must be unique")
        self.assertEqual(report["verdict"] == "PASS",
                         all(check["verdict"] == "PASS" for check in checks))
        # A failed verdict is not the existing success-only attestation schema.
        if code:
            self.assertNotEqual(report.get("result"), "pass")
        self.assert_redacted(json.dumps(report))
        return code, report, calls

    def test_invalid_origins_never_reflect_input_or_fetch(self):
        origins = (
            f"ftp://user:{TOKEN}@probe.example/",
            f"https://user:{TOKEN}@probe.example:bad/",
            f"ftp://user:{TOKEN}@probe.example:999999/",
            f"https://user:{TOKEN}@[broken/",
            f"https://probe.example/{SENTINEL}",
            f"https://probe.example?token={TOKEN}",
            f"https://probe.example#{SENTINEL}",
            f"https://{SENTINEL}:bad/",
            "https://", "https:///", "http://:8080", "https://@/",
            "https://probe.example:0", "https://probe.example:65536",
        )
        for origin in origins:
            with self.subTest(origin_kind=origins.index(origin)):
                code, out, err, calls = self.invoke(origin=origin)
                self.assert_redacted(out + err, origin)
                self.assertEqual(calls, [], "reject before fetching either route")
                self.assertEqual(code, 1)
                self.assertIn("FAIL", out)

    def test_in_cap_deep_json_on_either_route_is_an_ordinary_failed_check(self):
        # Construct wire JSON without invoking the fixture encoder recursively.
        nested = b"[" * 2000 + b"0" + b"]" * 2000
        for route, check_id in (("/health", "liveness"), ("/readyz", "readiness-shape")):
            payload = {"status": "ok"} if route == "/health" else ready_payload()
            raw = json.dumps(payload).encode()[:-1] + b', "unused":' + nested + b"}"
            self.assertLess(len(raw), probe.BODY_CAP)
            with self.subTest(route=route):
                code, out, err, _ = self.invoke({route: (200, raw)})
                self.assertEqual(code, 1)
                self.assertIn(f"FAIL {check_id}:", out)
                self.assertEqual(err, "")

    def test_malformed_remote_shapes_are_failed_checks_not_exceptions(self):
        malformed = (None, [], True, 17, SENTINEL, {"components": None},
                     {**ready_payload(), "components": [["gateway"]]},
                     {**ready_payload(), "jobs": [SENTINEL]},
                     {**ready_payload(), "jobs": {"counter": SENTINEL}})
        for value in malformed:
            with self.subTest(shape=type(value).__name__):
                code, out, err, _ = self.invoke({"/readyz": reply(value)})
                self.assertEqual(code, 1)
                self.assert_redacted(out + err)
                self.assertIn("FAIL", out)

    def test_json_failures_are_verdicts_not_success_evidence(self):
        nested = b"[" * 2000 + b"0" + b"]" * 2000
        with tempfile.TemporaryDirectory(dir=os.environ.get("PAPERCLIP_SCRATCH_DIR")) as tmp:
            evidence = Path(tmp) / "must-not-exist.json"
            code, report, _ = self.machine({"/health": (200, nested)}, "--evidence", str(evidence))
            self.assertEqual(code, 1)
            self.assertFalse(evidence.exists())
            self.assertEqual(report["verdict"], "FAIL")
            self.assertIn("liveness", {check["id"] for check in report["checks"]
                                       if check["verdict"] == "FAIL"})

    def test_text_failures_neither_create_nor_overwrite_success_evidence(self):
        bad = ready_payload()
        bad["build_revision"] = TOKEN
        with tempfile.TemporaryDirectory(dir=os.environ.get("PAPERCLIP_SCRATCH_DIR")) as tmp:
            evidence = Path(tmp) / "receipt.json"
            for preexisting in (False, True):
                if preexisting:
                    evidence.write_text("existing successful attestation\n")
                code, out, err, _ = self.invoke({"/readyz": reply(bad)}, "--evidence", str(evidence))
                self.assertEqual(code, 1)
                self.assert_redacted(out + err)
                if preexisting:
                    self.assertEqual(evidence.read_text(), "existing successful attestation\n")
                else:
                    self.assertFalse(evidence.exists())

    def test_real_transport_still_uses_get_and_refuses_redirects_offline(self):
        seen = []
        reads = []
        case = self

        class Response(io.BytesIO):
            status = 200

            def read(self, size=-1):
                reads.append(size)
                return super().read(size)

        def open_double(opener, request, *args, **kwargs):
            seen.append((request.get_method(), request.full_url, request.data))
            redirect_handlers = [handler for handler in opener.handlers
                                 if isinstance(handler, urllib.request.HTTPRedirectHandler)]
            case.assertTrue(redirect_handlers)
            for handler in redirect_handlers:
                redirected = handler.redirect_request(request, None, 302, "Found", {},
                                                       "https://redirect.example/" + TOKEN)
                case.assertIsNone(redirected, "redirect must never issue a second request")
            return Response(b'{"status":"ok"}')

        with mock.patch.object(urllib.request.OpenerDirector, "open", open_double), \
                mock.patch("socket.socket", side_effect=AssertionError("network forbidden")):
            status, raw = probe.fetch(ORIGIN + "/health", 5)
        self.assertEqual((status, raw), (200, b'{"status":"ok"}'))
        self.assertEqual(seen, [("GET", ORIGIN + "/health", None)])
        self.assertEqual(reads, [probe.BODY_CAP + 1])

if __name__ == "__main__":
    unittest.main()
