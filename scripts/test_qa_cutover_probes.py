"""Cutover acceptance probe regressions: fixture doubles only, no network or databases."""

import http.server
import io
import json
import sys
import threading
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import qa_cutover_probes as probe  # noqa: E402

HEALTH = (200, json.dumps({"status": "ok"}).encode())
PARKED = (503, json.dumps({
    "components": [["process", "ready"], ["gateway", "down"],
                   ["database", "down"], ["token_invalid", "ready"]],
    "jobs": {"counter": {"parked": True, "running": False}},
    "build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1",
}).encode())
READY = (200, json.dumps({
    "components": [["process", "ready"], ["gateway", "ready"]],
    "jobs": {"counter": {"parked": False, "running": True}},
    "build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1",
}).encode())
FENCED = (503, json.dumps({"error": "ownership_fenced", "reason": "parked"}).encode())

def double(mapping):
    def fetch(url):
        for suffix, answer in mapping.items():
            if url.endswith(suffix):
                if isinstance(answer, Exception):
                    raise answer
                return answer
        raise AssertionError(f"unexpected GET {url}")
    return fetch

def run(fetch_fn, *argv):
    out = io.StringIO()
    with redirect_stdout(out):
        code = probe.main(list(argv), fetch_fn=fetch_fn)
    return code, out.getvalue()


class BaseUrlTest(unittest.TestCase):
    def test_rejects_credentials_and_paths(self):
        for bad in ("http://user:pw@h/", "http://h/path", "ftp://h/"):
            args = probe.parse_args(["--base-url", bad])
            _, results = probe.run(args, fetch_fn=double({}))
            self.assertFalse(results[0].ok)
            self.assertIn("refusing", results[0].reason)

    def test_unusable_host_refused_before_any_fetch(self):
        # An overlong DNS label would raise UnicodeError inside getaddrinfo
        # (a ValueError, not an OSError), escaping the fetch guards with a
        # traceback; refuse it at admission with fixed vocabulary instead.
        args = probe.parse_args(["--base-url", f"http://{'a' * 70}/"])
        _, results = probe.run(args, fetch_fn=double({}))
        self.assertFalse(results[0].ok)
        self.assertIn("refusing", results[0].reason)
        self.assertNotIn("a" * 16, results[0].reason)
        self.assertEqual(results[0].code, "origin_bad_host")

    def test_truthful_503_with_gateway_ready_stays_green(self):
        body = (503, json.dumps({
            "components": [["process", "ready"], ["gateway", "ready"],
                           ["database", "down"]],
            "jobs": {"counter": {"parked": True, "running": False}},
            "build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1",
        }).encode())
        code, out = run(double({"/health": HEALTH, "/readyz": body}),
                        "--base-url", "http://h/")
        self.assertEqual(code, 0, out)
        self.assertIn("PASS gateway-state:", out)

class ParkedPreviewTest(unittest.TestCase):

    def test_expect_ready_fails_parked(self):
        code, out = run(double({"/health": HEALTH, "/readyz": PARKED}),
                        "--base-url", "http://127.0.0.1:8080", "--expect-ready")
        self.assertEqual(code, 1)
        self.assertIn("FAIL gateway-state:", out)
        self.assertIn("--expect-ready", out)

class LyingGateTest(unittest.TestCase):
    def test_200_with_parked_gateway_fails(self):
        body = (200, json.dumps({
            "components": [["process", "ready"], ["gateway", "down"]],
            "jobs": {"counter": {"parked": True, "running": False}},
            "build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1",
        }).encode())
        code, out = run(double({"/health": HEALTH, "/readyz": body}),
                        "--base-url", "http://h/")
        self.assertEqual(code, 1)
        self.assertIn("FAIL readiness-shape:", out)
        self.assertIn("disagrees with its breakdown", out)

    def test_503_with_ready_gateway_fails(self):
        body = (503, json.dumps({
            "components": [["process", "ready"], ["gateway", "ready"]],
            "jobs": {"counter": {"parked": True, "running": False}},
            "build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1",
        }).encode())
        code, out = run(double({"/health": HEALTH, "/readyz": body}),
                        "--base-url", "http://h/")
        self.assertEqual(code, 1)
        self.assertIn("FAIL readiness-shape:", out)

class FenceTest(unittest.TestCase):
    def test_ownership_refusal_fails(self):
        code, out = run(double({"/health": HEALTH, "/readyz": FENCED}),
                        "--base-url", "http://h/")
        self.assertEqual(code, 1)
        self.assertIn("FAIL readiness-shape:", out)
        self.assertIn("FAIL fence-watch:", out)

class DuplicateComponentTest(unittest.TestCase):
    def dup_body(self, pairs, status):
        return (status, json.dumps({
            "components": [[name, value] for name, value in pairs],
            "jobs": {"counter": {"parked": True, "running": False}},
            "build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1",
        }).encode())

    def assert_rejected(self, pairs, status):
        _, raw = self.dup_body(pairs, status)
        with self.assertRaisesRegex(probe.ProbeError, "repeats a component name"):
            probe.check_readyz_shape(status, raw)

    def test_ready_then_down_rejected(self):
        self.assert_rejected([("process", "ready"), ("gateway", "ready"),
                              ("gateway", "down")], 503)

class DuplicateJsonKeysTest(unittest.TestCase):
    """Wire-object duplicate JSON keys refuse before any grading.

    Plain json.loads keeps the last duplicate, so a repeated top-level
    ``components`` can mask gateway=down as ready. Every object at any
    depth is strict: identical repeats and both conflicting orders fail
    closed with fixed vocabulary, never echoing keys or values.
    """

    READY_PAIR = '[["process", "ready"], ["gateway", "ready"]]'
    DOWN_PAIR = '[["process", "ready"], ["gateway", "down"]]'

    def test_top_level_components_down_then_ready_refused(self):
        raw = ('{"components": ' + self.DOWN_PAIR
               + ', "jobs": {"counter": {"parked": true, "running": false}}, '
               + '"build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1", '
               + '"components": ' + self.READY_PAIR + '}').encode()
        with self.assertRaises(probe.ProbeError) as ctx:
            probe.check_readyz_shape(200, raw)
        self.assertEqual(str(ctx.exception),
                         "/readyz 200 carries duplicate JSON object keys")

    def test_escaped_key_spelling_counts_as_duplicate(self):
        raw = b'{"status": "ok", "\\u0073tatus": "ok"}'
        with self.assertRaises(probe.ProbeError) as ctx:
            probe.check_liveness(200, raw)
        self.assertEqual(str(ctx.exception),
                         "/health carries duplicate JSON object keys")

class UnknownComponentTest(unittest.TestCase):
    def unknown_body(self, extra, status=200):
        pairs = [("process", "ready"), ("gateway", "ready"), extra]
        return (status, json.dumps({
            "components": [[name, value] for name, value in pairs],
            "jobs": {"counter": {"parked": True, "running": False}},
            "build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1",
        }).encode())


def readyz_with_jobs(jobs, status=200):
    """Build a /readyz double from {name: (parked, age_seconds_or_None)}.

    age None omits last_success (a job with no success recorded yet). A
    3-tuple (parked, age, extra_dict) merges extra status fields such as
    consecutive_failures, last_error_class or last_start into the entry.
    """
    now_ms = int(time.time() * 1000)
    payload = {
        "components": [["process", "ready"], ["gateway", "ready"]],
        "jobs": {},
        "build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1",
    }
    for name, spec in jobs.items():
        parked, age = spec[0], spec[1]
        extra = spec[2] if len(spec) > 2 else {}
        entry = {"parked": parked, "running": not parked}
        if age is not None:
            entry["last_success"] = now_ms - age * 1000
        for key, value in extra.items():
            if key == "start_age" and value is not None:
                entry["last_start"] = now_ms - value * 1000
            else:
                entry[key] = value
        payload["jobs"][name] = entry
    return (status, json.dumps(payload).encode())

class CadenceTest(unittest.TestCase):
    def test_one_stale_job_fails_and_names_it(self):
        body = readyz_with_jobs({
            "counter": (False, 10),
            "rank": (False, 1400),  # fail line is 1320 s (2x600 + 120)
        })
        code, out = run(double({"/health": HEALTH, "/readyz": body}),
                        "--base-url", "http://h/")
        self.assertEqual(code, 1, out)
        self.assertIn("FAIL jobs-map:", out)
        self.assertIn("rank=", out)
        self.assertIn("stale", out)

    def test_never_succeeded_with_failures_fails_and_names_it(self):
        body = readyz_with_jobs({
            "counter": (False, None, {"consecutive_failures": 40,
                                      "last_error_class": "database"}),
        })
        code, out = run(double({"/health": HEALTH, "/readyz": body}),
                        "--base-url", "http://h/")
        self.assertEqual(code, 1, out)
        self.assertIn("FAIL jobs-map:", out)
        self.assertIn("counter", out)
        self.assertIn("consecutive failures", out)

    def test_degraded_503_with_failing_jobs_stays_green(self):
        # Truthful 503 (database down) without --expect-ready grades
        # truthfulness, not scheduler progress: failing jobs stay green.
        now_ms = int(time.time() * 1000)
        body = (503, json.dumps({
            "components": [["process", "ready"], ["gateway", "ready"],
                           ["database", "down"]],
            "jobs": {"counter": {"parked": False, "running": True,
                                 "consecutive_failures": 3,
                                 "last_error_class": "database",
                                 "last_start": now_ms - 5_000}},
            "build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1",
        }).encode())
        code, out = run(double({"/health": HEALTH, "/readyz": body}),
                        "--base-url", "http://h/")
        self.assertEqual(code, 0, out)
        self.assertIn("PASS jobs-map:", out)
        self.assertIn("freshness not graded", out)

class NonfiniteJobFieldTest(unittest.TestCase):
    """Nonfinite numeric job fields fail as structured jobs-map FAILs.

    Raw NaN/Infinity tokens and overflowing exponents (which decode to
    Infinity) must never traceback nor count as verified fresh; they fail
    the jobs-map check with bounded diagnostics naming the job and field.
    """

    def raw_body(self, counter_entry_raw):
        return (200, (
            '{"components": [["process", "ready"], ["gateway", "ready"]],'
            '"jobs": {"counter": ' + counter_entry_raw + '},'
            '"build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1"}').encode())

    def assert_structured_fail(self, counter_entry_raw, field):
        body = self.raw_body(counter_entry_raw)
        code, out = run(double({"/health": HEALTH, "/readyz": body}),
                        "--base-url", "http://h/")
        self.assertEqual(code, 1, out)
        self.assertIn("FAIL jobs-map:", out)
        self.assertIn("counter", out)
        self.assertIn("nonfinite", out.lower())
        self.assertIn(field, out)
        self.assertNotIn("Traceback", out)
        self.assertNotIn("jobs fresh within cadence", out)
        return out

    def test_nan_last_success_fails(self):
        self.assert_structured_fail(
            '{"parked": false, "running": true, "last_success": NaN}',
            "last_success")

class HugeMagnitudeTest(unittest.TestCase):
    """Absurd finite magnitudes are display-capped, never expanded digit
    for digit: an in-cap body must stay within the 16 KiB machine bound."""

    HUGE = 10 ** 4200


class FixedCadenceJobGradingTest(unittest.TestCase):
    """self_role_recovery (30 s cadence, 25 s timeout) and automod_expiry
    (60 s cadence, 5 s timeout) have fixed cadences, so they are graded with
    the same cadence+timeout / 2x cadence+timeout bands as their siblings."""

    # name: (warn line, max line), pinned from the Rust constants.
    BANDS = {
        "self_role_recovery": (55, 85),
        "automod_expiry": (65, 125),
    }

    def probe(self, jobs):
        return run(double({"/health": HEALTH, "/readyz": readyz_with_jobs(jobs)}),
                   "--base-url", "http://h/")

def counting_double():
    inner = double({"/health": HEALTH, "/readyz": READY})
    calls = []

    def fetch(url):
        calls.append(url)
        return inner(url)

    fetch.calls = calls
    return fetch


class BodyCapRefusalTests(unittest.TestCase):
    """Oversized bodies are refused before JSON parsing (M4.42)."""

    def padded(self, value, size):
        raw = json.dumps(value).encode()
        self.assertLessEqual(len(raw), size, "fixture must fit the target size")
        return raw + b" " * (size - len(raw))

    def test_valid_json_padded_past_cap_refuses_before_parsing(self):
        sentinel = "SENTINEL_BODY_cutover_padded"
        base = json.dumps({"status": "ok", "note": sentinel}).encode()
        health = base + b" " * (probe.BODY_CAP + 1 - len(base))
        self.assertEqual(len(health), probe.BODY_CAP + 1)
        self.assertEqual(json.loads(health)["note"], sentinel)
        code, out = run(double({"/health": (200, health), "/readyz": PARKED}),
                        "--base-url", "http://h/")
        self.assertEqual(code, 1, out)
        self.assertIn("FAIL liveness:", out)
        self.assertIn("/health answered over the body cap", out)
        self.assertNotIn(sentinel, out)

if __name__ == "__main__":
    unittest.main()
