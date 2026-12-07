"""Offline redirect-smoke fixtures; stdlib only, no network access."""

import contextlib
import http.client
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_redirect_smoke as smoke  # noqa: E402

STAGING = "https://two-bot-next-staging.example-sub.workers.dev"
SLUG = "staging-smoke-unknown-slug"
SENTINEL = "RAW_SECRET_SENTINEL_never_disclose_database_password"

HEALTHZ = (200, {"content-type": "text/plain"}, b"ok\n")
# The deployed Worker-level guard answers `not found` (no trailing newline);
# redirect.ts answers `not found\n`. Both are the documented 404-with-no-lookup.
RESERVED = (404, {"content-type": "text/plain;charset=UTF-8"}, b"not found")
RESERVED_REDIRECT_LAYER = (404, {"content-type": "text/plain"}, b"not found\n")
UNKNOWN_404 = (404, {"content-type": "text/plain"}, b"not found\n")
UNKNOWN_FALLBACK = (302, {"location": "https://discord.gg/fallbackCode",
                           "cache-control": "no-store, no-cache, must-revalidate",
                           "referrer-policy": "no-referrer"}, b"redirecting\n")
MISCONFIGURED = (503, {"retry-after": "30"}, b"redirect service misconfigured\n")
UNAVAILABLE = (503, {"retry-after": "30"}, b"temporarily unavailable\n")
BAD_CAMPAIGN = (500, {"content-type": "text/plain"}, b"misconfigured campaign\n")

class RedirectSmokeTests(unittest.TestCase):
    def setUp(self):
        # Any real HTTP is a test failure: the smoke only gets fake fetches here.
        guard = mock.patch.object(smoke.urllib.request.OpenerDirector, "open",
                                  side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        self.requested = []
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.evidence = str(Path(tmp.name) / "evidence.json")

    def fetch(self, responses):
        routes = dict(responses)

        def fake(url):
            self.requested.append(url)
            if url not in routes:
                raise AssertionError(f"unexpected offline fixture route: {url}")
            response = routes[url]
            if isinstance(response, Exception):
                raise response
            status, headers, body = response
            return status, dict(headers), body
        return fake

    def argv(self, *extra):
        return ["--staging-url", STAGING, "--unknown-slug", SLUG,
                "--evidence", self.evidence, *extra]

    def run_smoke(self, responses, *extra):
        args = smoke.parse_args(self.argv(*extra))
        with mock.patch.dict(os.environ, {}, clear=True):
            origin, results = smoke.run(args, self.fetch(responses))
        return origin, {result.name: result for result in results}

    def all_pass(self, responses):
        origin, results = self.run_smoke(responses)
        self.assertEqual(origin, STAGING)
        self.assertEqual({name for name, result in results.items() if result.ok},
                         {"healthz", "reserved", "unknown"})
        return results

    def assert_only_failure(self, name, reason, results):
        self.assertEqual({n for n, r in results.items() if r.ok},
                         {"healthz", "reserved", "unknown"} - {name})
        self.assertIn(reason, results[name].reason)

    def test_refuses_every_non_staging_origin_without_a_request(self):
        for url in ("https://two-bot-next-production.example-sub.workers.dev",
                    "https://two-bot-next.example-sub.workers.dev",
                    "https://go.two.gg",
                    "http://two-bot-next-staging.example-sub.workers.dev",
                    "https://two-bot-next-staging.example-sub.workers.dev:8443",
                    "https://user@two-bot-next-staging.example-sub.workers.dev",
                    "https://two-bot-next-staging.example-sub.workers.dev.evil.test",
                    "https://two-bot-next-staging.example-sub.workers.dev/healthz",
                    "https://two-bot-next-staging.example-sub.workers.dev/?x=1",
                    "https://[::1"):
            with self.subTest(url=url):
                self.requested.clear()
                args = smoke.parse_args(["--staging-url", url, "--evidence", self.evidence])
                origin, results = smoke.run(args, self.fetch({}))
                self.assertIsNone(origin)
                self.assertFalse(results[0].ok)
                self.assertIn("two-bot-next-staging", results[0].reason)
                self.assertEqual(self.requested, [])

    def test_default_fetch_never_follows_redirects(self):
        handler = next(handler for handler in smoke.no_redirect_opener().handlers
                       if isinstance(handler, smoke.urllib.request.HTTPRedirectHandler))
        self.assertIsNone(handler.redirect_request(None, None, 302, "Found", {},
                                                   "https://elsewhere"))

if __name__ == "__main__":
    unittest.main()
