"""Offline health-contract probe fixtures; stdlib only, no network access."""

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_health_contract_probe as probe  # noqa: E402

STAGING = "https://two-bot-next-staging.example-sub.workers.dev"

def components(*pairs):
    return [[name, status] for name, status in pairs]

def body(value, status=200):
    return status, {}, json.dumps(value).encode()

READY = {
    "components": components(("process", "ready"), ("gateway", "ready"),
                             ("database", "ready"), ("token_invalid", "ready")),
    "jobs": {},
    "build_revision": "0123456789abcdef0123456789abcdef01234567",
    "build_id": "1-1",
}

class HealthContractProbeTests(unittest.TestCase):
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
            response = routes[url]
            if isinstance(response, Exception):
                raise response
            return response
        return fake

    def drive(self, routes, *extra, env=None):
        out = io.StringIO()
        argv = ["--staging-url", STAGING, "--evidence", self.evidence, *extra]
        with mock.patch.dict(os.environ, env or {}, clear=True), \
                redirect_stdout(out):
            code = probe.main(argv, fetch_fn=self.fetch(routes))
        lines = out.getvalue().splitlines()
        named = {}
        for line in lines[:-1]:
            head, _, _ = line.partition(":")
            named[head] = line
        return code, named, lines[-1]

    def assert_only_failure(self, name, reason, code, results):
        self.assertEqual(code, 1)
        self.assertEqual(set(results),
                         {f"{'FAIL' if n == name else 'PASS'} {n}"
                          for n in ("health", "readyz", "build")})
        self.assertIn(reason, results[f"FAIL {name}"])

    def assert_readyz_unreadable(self, reason, code, results):
        # An unparseable readyz body fails both the breakdown and the build
        # identity (no body to read it from); health still answers.
        self.assertEqual(code, 1)
        self.assertEqual(set(results), {"PASS health", "FAIL readyz", "FAIL build"})
        self.assertIn(reason, results["FAIL readyz"])
        self.assertIn("no readyz body", results["FAIL build"])

    def test_preview_requires_a_closed_receipt_on_the_only_readiness_get(self):
        sha = READY["build_revision"]
        authority = "Bearer " + "synthetic".ljust(32, "0")
        env = dict(STAGING_PREVIEW_AUTHORIZATION=authority, GITHUB_SHA=sha, GITHUB_RUN_ID="1",
                   GITHUB_RUN_ATTEMPT="1", STAGING_USE_DEPLOYMENT="worker-A", STAGING_USE_EXPIRES_AT="2000000000000")
        receipt = dict(registry="pass", command="automod-preview", deploymentId="worker-A", sha=sha,
                       runId="1", runAttempt=1, expiresAt=2000000000000)
        def fake(url, *, headers=None):
            self.requested.append((url, headers and headers["Authorization"]))
            if url.endswith("/health"):
                return body({"status": "ok"})
            return 200, {"x-two-worker-version": "worker-A", probe.PREVIEW_HEADER: json.dumps(
                value, separators=(",", ":"))}, body(READY)[2]
        for value in (receipt, {**receipt, "runAttempt": 2}, {**receipt, "debug": authority}, None):
            self.requested.clear()
            with mock.patch.dict(os.environ, env, clear=True), redirect_stdout(io.StringIO()):
                code = probe.main(["--staging-url", STAGING, "--expected-sha", sha, "--evidence", self.evidence], fetch_fn=fake)
            self.assertEqual(self.requested, [(STAGING + "/health", None), (STAGING + "/readyz", authority)])
            expected = (0, receipt) if value is receipt else (1, None)
            self.assertEqual((code, json.loads(Path(self.evidence).read_text()).get("automod_preview")), expected)

    def test_production_origin_refuses_before_any_request(self):
        routes = {}
        code, _, _ = self.drive(routes, "--staging-url",
                              "https://two-bot-next.example-sub.workers.dev")
        self.assertEqual(code, 2)
        self.assertEqual(self.requested, [])

    def test_all_ready_passes_and_records_build_identity(self):
        routes = {STAGING + "/health": body({"status": "ok"}),
                  STAGING + "/readyz": body(dict(READY))}
        code, results, summary = self.drive(routes)
        self.assertEqual(code, 0)
        self.assertEqual(set(results), {"PASS health", "PASS readyz", "PASS build"})
        self.assertIn("3/3 checks passed", summary)
        receipt = json.loads(Path(self.evidence).read_text())
        self.assertEqual(receipt["origin"], STAGING)
        self.assertEqual(receipt["result"], "pass")
        self.assertEqual(receipt["build_revision"], "0123456789abcdef0123456789abcdef01234567")
        self.assertEqual(receipt["build_id"], "1-1")
        self.assertIsNone(receipt["gateway_failure_class"])
        self.assertIsNone(receipt["gateway_failure_root_cause"])
        self.assertEqual([(check["check"], check["verdict"]) for check in receipt["checks"]],
                         [("health", "pass"), ("readyz", "pass"), ("build", "pass")])

    def test_contract_failures_have_receipts_not_invented_states(self):
        invalid = [None, [], "secret-like-invalid-body", 42,
                   dict(READY, components=None), dict(READY, jobs=[]),
                   dict(READY, gateway_failure={"phase": "secret-like-phase", "class": "down"})]
        for bad_state in ("secret-like-state", None, [], {}, 1, True):
            invalid.append(dict(READY, components=components(
                ("process", "ready"), ("gateway", bad_state),
                ("database", "ready"), ("token_invalid", "ready"))))
        invalid.extend([
            dict(READY, components=READY["components"][:-1]),
            dict(READY, components=READY["components"] + [["secret-like-component", "ready"]]),
            dict(READY, components=READY["components"] + [["gateway", "down"]]),
        ])
        responses = [body(value, 503) for value in invalid]
        responses.extend([(503, {}, b'secret-like-malformed-json'),
                          (503, {}, b'{"components":[],"components":[]}'),
                          (503, {}, b'X' * (probe.BODY_CAP + 1))])
        for response in responses:
            with self.subTest(response=response[:1]):
                before = len(self.requested)
                code, results, _ = self.drive({STAGING + "/health": body({"status": "ok"}),
                                              STAGING + "/readyz": response})
                self.assertEqual(code, 1)
                receipt = json.loads(Path(self.evidence).read_text())
                self.assertEqual(receipt["readiness"], {"http_status": 503,
                                 "failure_class": "contract_failure", "components": {}})
                self.assertEqual(receipt["build_failure_class"], "build_identity_unavailable")
                self.assertIsNone(receipt["gateway_failure_class"])
                self.assertEqual(self.requested[before:], [STAGING + "/health", STAGING + "/readyz"])
                self.assertNotIn("secret-like", json.dumps(receipt) + str(results))

    def test_transport_boundary_retains_status_only_after_headers(self):
        for status in (None, 200, 503):
            for error in (OSError("secret-like-error"), TimeoutError("secret-like-timeout"),
                          probe.urllib.error.URLError("secret-like-url"),
                          probe.http.client.IncompleteRead(b"secret-like-partial-body")):
                with self.subTest(status=status, error=type(error).__name__):
                    reads = []
                    requested = []

                    class Response(io.BytesIO):
                        headers = {"secret-like-header": "secret-like-value"}

                        def read(self, n=-1):
                            reads.append(n)
                            raise error

                    response = Response(b"secret-like-body")
                    response.status = status
                    self.addCleanup(response.close)

                    def open_response(request, timeout=None):
                        requested.append(request.full_url)
                        self.assertEqual(timeout, probe.TIMEOUT_SECONDS)
                        if request.full_url == STAGING + "/health":
                            health = io.BytesIO(b'{"status":"ok"}')
                            health.status, health.headers = 200, {}
                            return health
                        self.assertEqual(request.full_url, STAGING + "/readyz")
                        if status is None:
                            raise error
                        if status == 503:
                            raise probe.urllib.error.HTTPError(
                                request.full_url, status, "secret-like-reason",
                                response.headers, response)
                        return response

                    opener = mock.Mock()
                    opener.open.side_effect = open_response
                    out = io.StringIO()
                    with mock.patch.object(probe.urllib.request, "build_opener", return_value=opener), \
                            mock.patch.object(probe.time, "sleep", side_effect=AssertionError("retry sleep")), \
                            mock.patch.dict(os.environ, {}, clear=True), redirect_stdout(out):
                        code = probe.main(["--staging-url", STAGING, "--evidence", self.evidence],
                                          fetch_fn=probe.fetch)
                    raw = Path(self.evidence).read_text()
                    receipt = json.loads(raw)
                    self.assertEqual(code, 1)
                    self.assertEqual(receipt["result"], "fail")
                    self.assertEqual(receipt["readiness"], {"http_status": status,
                                     "failure_class": "transport_failure", "components": {}})
                    self.assertEqual(receipt["build_failure_class"], "build_identity_unavailable")
                    self.assertIsNone(receipt["build_revision"])
                    self.assertIsNone(receipt["build_id"])
                    self.assertIsNone(receipt["gateway_failure_class"])
                    self.assertIsNone(receipt["gateway_failure_root_cause"])
                    self.assertEqual(requested, [STAGING + "/health", STAGING + "/readyz"])
                    self.assertEqual(reads, [] if status is None else [probe.BODY_CAP + 1])
                    self.assertLess(len(raw), 4096)
                    self.assertNotIn("secret-like", raw + out.getvalue())

    def test_receipt_is_bounded_and_drops_arbitrary_fields(self):
        sentinel = "secret-like-token-user-message-raw-error"
        value = dict(READY, jobs={sentinel: [sentinel] * 100}, unknown=sentinel,
                     gateway_failure={"phase": "durable_gateway", "class": "gateway_runtime_failed",
                                      "root_cause": sentinel, "detail": sentinel})
        code, results, _ = self.drive({STAGING + "/health": body({"status": "ok"}),
                                      STAGING + "/readyz": body(value)},
                                     "--expected-sha", READY["build_revision"])
        receipt = Path(self.evidence).read_text()
        self.assertEqual(code, 0)
        self.assertLess(len(receipt), 4096)
        self.assertNotIn(sentinel, receipt + str(results))
        self.assertEqual(json.loads(receipt)["readiness"]["components"], dict(READY["components"]))

    def test_expected_sha_match_and_mismatch(self):
        routes = {STAGING + "/health": body({"status": "ok"}),
                  STAGING + "/readyz": body(dict(READY))}
        code, _, _ = self.drive(routes, "--expected-sha", "0123456789abcdef0123456789abcdef01234567")
        self.assertEqual(code, 0)
        code, results, _ = self.drive(routes, "--expected-sha", "fedcba9876543210fedcba9876543210fedcba98")
        self.assert_only_failure("build", "does not match the expected SHA", code, results)

    def test_empty_supplied_pin_refuses_before_requests_or_evidence(self):
        for extra, env in ((("--expected-sha", ""), {}), ((), {"EXPECTED_SHA": ""})):
            with self.subTest(source="cli" if extra else "env"):
                code, results, _ = self.drive({}, *extra, env=env)
                self.assertEqual(code, 2)
                self.assertEqual(set(results), {"FAIL origin"})
                self.assertEqual(self.requested, [])
                self.assertFalse(Path(self.evidence).exists())

    def test_checkpoint_failure_drops_unreviewed_cause_and_details(self):
        failed_read = dict(READY)
        failed_read["components"] = components(("process", "ready"), ("gateway", "down"),
                                               ("database", "ready"), ("token_invalid", "ready"))
        sentinel = "sensitive-fixture-detail"
        for claimed_cause in ("schema", "acl", "connectivity"):
            with self.subTest(claimed_cause=claimed_cause):
                failed_read["gateway_failure"] = {
                    "phase": "durable_gateway", "class": "checkpoint_load_failed",
                    "root_cause": claimed_cause, "detail": sentinel,
                }
                routes = {STAGING + "/health": body({"status": "ok"}),
                          STAGING + "/readyz": body(failed_read, status=503)}
                code, results, _ = self.drive(routes)
                self.assert_only_failure("readyz", "checkpoint read failed", code, results)
                receipt = json.loads(Path(self.evidence).read_text())
                self.assertEqual(receipt["gateway_failure_root_cause"], "unverified")
                self.assertNotIn(sentinel, "\n".join(results.values()))
                self.assertNotIn(sentinel, json.dumps(receipt))

    def test_unknown_failure_class_refuses_without_echoing_details(self):
        unknown = dict(READY)
        unknown["components"] = components(("process", "ready"), ("gateway", "down"),
                                           ("database", "ready"), ("token_invalid", "ready"))
        sentinel = "sensitive-fixture-detail"
        unknown["gateway_failure"] = {"phase": "durable_gateway", "class": sentinel,
                                      "detail": sentinel}
        routes = {STAGING + "/health": body({"status": "ok"}),
                  STAGING + "/readyz": body(unknown, status=503)}
        code, results, _ = self.drive(routes)
        self.assert_readyz_unreadable("outside the fixed vocabulary", code, results)
        receipt = json.loads(Path(self.evidence).read_text())
        self.assertEqual(receipt["result"], "fail")
        self.assertIsNone(receipt["gateway_failure_class"])
        self.assertIsNone(receipt["gateway_failure_root_cause"])
        self.assertNotIn(sentinel, "\n".join(results.values()))
        self.assertNotIn(sentinel, json.dumps(receipt))

    def nested_array_body(self, depth=30000):
        raw = ("[" * depth + "]" * depth).encode()
        self.assertLess(len(raw), probe.BODY_CAP,
                        "deeply nested fixture must fit the body cap")
        return raw

    def nested_object_body(self, depth=10000):
        raw = ('{"a":' * depth + "1" + "}" * depth).encode()
        self.assertLess(len(raw), probe.BODY_CAP,
                        "deeply nested fixture must fit the body cap")
        return raw

    def test_deeply_nested_array_readyz_refuses_as_malformed(self):
        raw = self.nested_array_body()
        routes = {STAGING + "/health": body({"status": "ok"}),
                  STAGING + "/readyz": (503, {}, raw)}
        code, results, _ = self.drive(routes)
        self.assert_readyz_unreadable("without the bot's component breakdown",
                                      code, results)
        text = "\n".join(results.values())
        self.assertNotIn("Traceback", text)
        self.assertNotIn("[[[[[", text)
        self.assertNotIn("RecursionError", text)
        receipt = json.loads(Path(self.evidence).read_text())
        self.assertEqual(receipt["result"], "fail")
        self.assertIsNone(receipt["gateway_failure_class"])

    def test_non_printable_build_identity_refuses_without_echo(self):
        for field, value in (("build_revision", "\ud800"),
                             ("build_revision", "abc\nPASS health: forged"),
                             ("build_revision", "日本語"),
                             ("build_id", "1\n-1")):
            with self.subTest(field=field, value=value):
                routes = {STAGING + "/health": body({"status": "ok"}),
                          STAGING + "/readyz": body(dict(READY, **{field: value}))}
                code, results, _ = self.drive(routes)
                self.assert_only_failure(
                    "build", "readyz without the compiled build_revision/build_id",
                    code, results)
                self.assertNotIn("forged", "\n".join(results.values()))
                receipt = json.loads(Path(self.evidence).read_text())
                self.assertIsNone(receipt[field])

    def test_redirect_target_is_observed_not_followed(self):
        routes = {STAGING + "/health": body({"status": "ok"}),
                  STAGING + "/readyz": probe.urllib.error.HTTPError(
                      STAGING + "/readyz", 302, "Found", {"Location": "https://elsewhere.test/"}, None)}
        code, results, _ = self.drive(routes)
        self.assertEqual(code, 1)
        self.assertIn("FAIL readyz", set(results))
        self.assertEqual(self.requested, [STAGING + "/health", STAGING + "/readyz"])

    def dup_value(self, pairs, status=200):
        value = dict(READY)
        value["components"] = components(*pairs)
        return status, value

    def test_duplicate_down_then_ready_rejected_before_verdict(self):
        _, value = self.dup_value((("process", "ready"), ("gateway", "down"),
                                   ("database", "ready"), ("token_invalid", "ready"),
                                   ("gateway", "ready")))
        with self.assertRaisesRegex(probe.ProbeError, "repeats a component name"):
            probe.parse_readyz(200, value)

    def test_duplicate_diagnostic_echoes_no_component_data(self):
        sentinel = "SENTINEL_dup_health_abc123"
        _, value = self.dup_value((("process", "ready"), ("gateway", "ready"),
                                   ("database", "ready"), ("token_invalid", "ready"),
                                   (sentinel, "ready"), (sentinel, "down")), status=503)
        with self.assertRaises(probe.ProbeError) as ctx:
            probe.parse_readyz(503, value)
        self.assertIn("repeats a component name", str(ctx.exception))
        self.assertNotIn(sentinel, str(ctx.exception))

    def test_unknown_ready_down_starting_refused(self):
        for extra_status, http_status in (("ready", 200), ("down", 503), ("starting", 503)):
            with self.subTest(extra_status=extra_status):
                _, value = self.dup_value((("process", "ready"), ("gateway", "ready"),
                                           ("database", "ready"), ("token_invalid", "ready"),
                                           (("voice", extra_status))), status=http_status)
                with self.assertRaisesRegex(probe.ProbeError, "unknown component name"):
                    probe.parse_readyz(http_status, value)

class BodyCapRefusalTests(unittest.TestCase):
    """Oversized bodies are refused before JSON parsing (M4.42)."""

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
            response = routes[url]
            if isinstance(response, Exception):
                raise response
            return response
        return fake

    def drive(self, routes, *extra, env=None):
        out = io.StringIO()
        argv = ["--staging-url", STAGING, "--evidence", self.evidence, *extra]
        with mock.patch.dict(os.environ, env or {}, clear=True), \
                redirect_stdout(out):
            code = probe.main(argv, fetch_fn=self.fetch(routes))
        lines = out.getvalue().splitlines()
        named = {}
        for line in lines[:-1]:
            head, _, _ = line.partition(":")
            named[head] = line
        return code, named, lines[-1]

    def padded(self, value, size):
        raw = json.dumps(value).encode()
        self.assertLessEqual(len(raw), size, "fixture must fit the target size")
        return raw + b" " * (size - len(raw))

    def test_valid_json_padded_past_cap_refuses_before_parsing(self):
        sentinel = "SENTINEL_BODY_health_padded"
        base = json.dumps({"status": "ok", "note": sentinel}).encode()
        health = base + b" " * (probe.BODY_CAP + 1 - len(base))
        self.assertEqual(len(health), probe.BODY_CAP + 1)
        self.assertEqual(json.loads(health)["note"], sentinel)
        routes = {STAGING + "/health": (200, {}, health),
                  STAGING + "/readyz": (200, {}, json.dumps(dict(READY)).encode())}
        code, results, _ = self.drive(routes)
        self.assertEqual(code, 1, results)
        self.assertIn("health probe answered over the body cap", results["FAIL health"])
        self.assertNotIn(sentinel, results["FAIL health"])
        self.assertNotIn(STAGING, results["FAIL health"])

if __name__ == "__main__":
    unittest.main()
