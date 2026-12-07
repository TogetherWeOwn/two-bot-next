"""Offline passive production probe fixtures; stdlib only, no network access."""

import importlib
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
probe = importlib.import_module("prod_passive_probe")

PROD = "https://two-bot-next.example-sub.workers.dev"
PROD_ALT = "https://two-bot-next-production.example-sub.workers.dev"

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

class ProdPassiveProbeTests(unittest.TestCase):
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

    def drive(self, routes, *extra, env=None, origin=PROD):
        out = io.StringIO()
        argv = ["--prod-url", origin, "--evidence", self.evidence, *extra]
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

    def test_staging_origin_refuses_before_any_request(self):
        routes = {}
        code, _, _ = self.drive(
            routes, origin="https://two-bot-next-staging.example-sub.workers.dev")
        self.assertEqual(code, 2)
        self.assertEqual(self.requested, [])

    def test_credentialed_origin_refuses_before_any_request(self):
        routes = {}
        code, _, _ = self.drive(
            routes, origin="https://user@two-bot-next.example-sub.workers.dev")
        self.assertEqual(code, 2)
        self.assertEqual(self.requested, [])

    def test_unknown_failure_class_refused_without_echo(self):
        bad = dict(READY)
        sentinel = "sensitive-fixture-detail"
        bad["gateway_failure"] = {"phase": "durable_gateway",
                                  "class": sentinel}
        routes = {PROD + "/health": body({"status": "ok"}),
                  PROD + "/readyz": body(bad)}
        code, results, _ = self.drive(routes)
        self.assertEqual(code, 1)
        self.assertIn("FAIL readyz", set(results))
        self.assertNotIn(sentinel, "\n".join(results.values()))
        receipt = json.loads(Path(self.evidence).read_text())
        self.assertNotIn(sentinel, json.dumps(receipt))

if __name__ == "__main__":
    unittest.main()
