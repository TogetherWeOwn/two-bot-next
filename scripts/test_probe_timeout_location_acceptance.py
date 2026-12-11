#!/usr/bin/env python3

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import qa_cutover_probes as cutover
import staging_probe

STAGING = "https://two-bot-next-staging.5150.workers.dev"
VERSION = "f8b7cc48-cdc4-4951-b498-8b25ce7e8664"
SLUG = "probe-0123456789ab"
STAGING_READY = {
    "components": [["process", "ready"], ["gateway", "ready"], ["database", "ready"]],
    "jobs": {},
}

INVALID_TIMEOUTS = (
    "nan", "NaN", "inf", "-inf", "Infinity", "0", "0.0", "-0", "-1", "-0.5", "1e9",
)
VALID_TIMEOUTS = ("0.5", "1", "5", "20", "30")

CRED_CORE = "Cred" + "NeverEcho" + "4L"
CTL_CORE = "Ctl" + "NeverEcho" + "5M"
FB_CORE = "Fallback" + "NeverEcho" + "6N"
SLUG_CORE = "Slug" + "NeverEcho" + "7P"

CRED_URL = "https" + "://" + "user" + ":" + CRED_CORE + "@" + "evil.invalid" + "/cb"
CTL_URL = "https" + "://" + "evil.invalid" + "/" + "\x1b[2J" + CTL_CORE
FB_URL = "https://discord.gg/" + FB_CORE
SLUG_URL = "https" + "://" + "evil.invalid" + "/" + SLUG_CORE

LOCATION_FRAGMENTS = (CRED_URL, CTL_URL, FB_URL, SLUG_URL,
                      CRED_CORE, CTL_CORE, FB_CORE, SLUG_CORE)

def staging_healthy_fetch(method, path):
    text = {"content-type": "text/plain"}
    if path == "/health":
        return staging_probe.Reply(200, {"content-type": "application/json"},
                                   '{"status":"ok"}')
    if path == "/readyz":
        return staging_probe.Reply(200, {"content-type": "application/json"},
                                   json.dumps(STAGING_READY))
    if path == "/healthz":
        return staging_probe.Reply(200, text, "ok\n")
    if path == "/ops/metrics":
        return staging_probe.Reply(404, text, "not found")
    if path in staging_probe.HEALTHZ_ALIASES or path in staging_probe.METRICS_ALIASES:
        return staging_probe.Reply(404, text, "not found\n")
    if method == "HEAD" and path == "/":
        return staging_probe.Reply(404, text, "not found\n")
    return staging_probe.Reply(404, text, "not found\n")

def cutover_healthy_double():
    health = (200, json.dumps({"status": "ok"}).encode())
    readyz = (200, json.dumps({
        "components": [["process", "ready"], ["gateway", "ready"]],
        "jobs": {"counter": {"parked": False, "running": True}},
        "build_revision": "0123456789abcdef0123456789abcdef01234567", "build_id": "700-1",
    }).encode())
    calls = []

    def fetch(url):
        calls.append(url)
        if url.endswith("/health"):
            return health
        if url.endswith("/readyz"):
            return readyz
        raise AssertionError(f"unexpected GET {url}")

    fetch.calls = calls
    return fetch

class NoEchoAssertions:
    def assert_clean(self, fragments, texts, label):
        for fragment in fragments:
            for text in texts:
                self.assertFalse(fragment in text, f"echoed Location fragment ({label})")

class StagingProbeTimeoutTests(unittest.TestCase):
    def run_main(self, timeout_value):
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(staging_probe, "make_fetch") as transport, \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            transport.side_effect = lambda origin, timeout: staging_healthy_fetch
            # `=` form: argparse only exempts digit-negatives (`-1`) from
            # option parsing, so `-inf` must ride on `=` to reach validation.
            code = staging_probe.main(["--base-url", STAGING,
                                       "--worker-version", VERSION,
                                       f"--timeout={timeout_value}"])
        return code, out.getvalue(), err.getvalue(), transport

class CutoverProbeTimeoutTests(unittest.TestCase):
    def run_main(self, timeout_value):
        fetch = cutover_healthy_double()
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = cutover.main(["--base-url", "http://h/", f"--timeout={timeout_value}"],
                                fetch_fn=fetch)
        return code, out.getvalue(), err.getvalue(), fetch

class LocationNoEchoTests(NoEchoAssertions, unittest.TestCase):
    def test_request_entries_carry_no_raw_location(self):
        def hostile(method, path):
            return staging_probe.Reply(200, {"location": CRED_URL}, '{"status":"ok"}')

        seen = []
        probe = staging_probe.Probe("health", hostile, seen)
        staging_probe.probe_health(probe)
        result = probe.result()
        self.assertEqual(result["verdict"], "PASS")
        self.assert_clean(LOCATION_FRAGMENTS, [json.dumps(result)], "request entry")

        def plain(method, path):
            return staging_probe.Reply(200, {}, '{"status":"ok"}')

        plain_probe = staging_probe.Probe("health", plain, [])
        staging_probe.probe_health(plain_probe)
        plain_result = plain_probe.result()
        self.assert_clean(LOCATION_FRAGMENTS, [json.dumps(plain_result)], "plain entry")
        self.assertNotEqual(result["requests"], plain_result["requests"],
                            "a Location-bearing reply must stay distinguishable")

    def hostile_surface(self, method, path):
        if path == "/health":
            return staging_probe.Reply(200, {"location": CRED_URL}, '{"status":"ok"}')
        if path == "/readyz":
            return staging_probe.Reply(200, {"content-type": "application/json"},
                                       json.dumps(STAGING_READY))
        if path == "/healthz":
            return staging_probe.Reply(200, {"content-type": "text/plain"}, "ok\n")
        if path == "/ops/metrics":
            return staging_probe.Reply(404, {"content-type": "text/plain"}, "not found")
        if path in staging_probe.HEALTHZ_ALIASES or path in staging_probe.METRICS_ALIASES:
            return staging_probe.Reply(404, {"content-type": "text/plain"}, "not found\n")
        if method == "HEAD" and path == "/":
            return staging_probe.Reply(
                302, {"location": FB_URL, "cache-control": "no-store"}, "")
        if method == "HEAD":
            return staging_probe.Reply(302, {"location": SLUG_URL}, "")
        return staging_probe.Reply(404, {"content-type": "text/plain"}, "not found\n")

    def run_main_hostile(self, extra_args):
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(staging_probe, "fence", return_value=STAGING), \
                mock.patch.object(staging_probe, "make_fetch",
                                  return_value=self.hostile_surface), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = staging_probe.main(["--base-url", STAGING,
                                       "--worker-version", VERSION,
                                       "--timeout", "5", *extra_args])
        return code, out.getvalue(), err.getvalue()


if __name__ == "__main__":
    unittest.main()
