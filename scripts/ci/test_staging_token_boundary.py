"""The staging Cloudflare token boundary check (#3051) fails closed."""

import io
import sys
import unittest
import urllib.error
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import staging_token_boundary as boundary

ACCOUNT = "a" * 32
TOKEN = "t" * 40


def answers(production=403, staging=200, overrides=None):
    overrides = overrides or {}

    def status(account, token, name, write):
        if (name, write) in overrides:
            return overrides[(name, write)]
        return staging if name in boundary.STAGING_WORKERS else production

    return status


class BoundaryTest(unittest.TestCase):
    def test_a_confined_token_passes(self):
        self.assertEqual(boundary.check(ACCOUNT, TOKEN, answers()), [])

    def test_any_production_answer_but_403_fails_for_reads_and_writes(self):
        for name in boundary.PRODUCTION_WORKERS:
            for write in (False, True):
                for code in (200, 400, 404, 500):
                    with self.subTest(name=name, write=write, code=code):
                        failures = boundary.check(ACCOUNT, TOKEN, answers(overrides={(name, write): code}))
                        self.assertEqual(len(failures), 1)
                        self.assertIn(name, failures[0])

    def test_an_account_wide_token_fails_every_production_probe(self):
        failures = boundary.check(ACCOUNT, TOKEN, answers(production=400))
        self.assertEqual(len(failures), 2 * len(boundary.PRODUCTION_WORKERS))

    def test_a_token_that_cannot_reach_staging_fails_instead_of_looking_safe(self):
        failures = boundary.check(ACCOUNT, TOKEN, answers(staging=403))
        self.assertEqual(len(failures), len(boundary.STAGING_WORKERS))

    def test_the_write_probe_cannot_deploy_anything(self):
        self.assertNotIn(b"main_module", boundary.NEVER_VALID_UPLOAD)
        self.assertNotIn(b'name="worker.js"', boundary.NEVER_VALID_UPLOAD)

    def test_probe_requests_target_settings_and_versions_with_the_bearer_token(self):
        seen = []

        def fake(request):
            seen.append((request.get_method(), request.full_url, request.get_header("Authorization")))
            return 403

        with patch.object(boundary, "_status", fake):
            boundary.probe(ACCOUNT, TOKEN, "two-bot-next-production", False)
            boundary.probe(ACCOUNT, TOKEN, "two-bot-next-production", True)
        base = f"{boundary.API}/accounts/{ACCOUNT}/workers/scripts/two-bot-next-production"
        self.assertEqual(seen, [("GET", f"{base}/settings", f"Bearer {TOKEN}"),
                                ("POST", f"{base}/versions", f"Bearer {TOKEN}")])

    def test_containers_read_probe_targets_the_applications_list(self):
        seen = []

        def fake(request):
            seen.append((request.get_method(), request.full_url))
            return 200

        with patch.object(boundary, "_status", fake):
            self.assertEqual(boundary.containers_read_status(ACCOUNT, TOKEN), 200)
        self.assertEqual(seen, [("GET", f"{boundary.API}/accounts/{ACCOUNT}/containers/applications")])

    def test_every_other_listed_worker_must_be_refused_too(self):
        failures = boundary.check(ACCOUNT, TOKEN, status=answers(overrides={("kofra-api", True): 400}),
                                  others=["kofra-api", "kofra-site"])
        self.assertEqual(failures, ["kofra-api: write probe answered 400, expected 403"])

    def test_the_account_listing_is_read_with_the_probe_token_and_validated(self):
        class Response:
            def __init__(self, body):
                self.body = body

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

            def read(self, limit=None):
                return self.body

        class Opener:
            def __init__(self, body):
                self.body = body
                self.requests = []

            def open(self, request, timeout=None):
                self.requests.append(request)
                return Response(self.body)

        opener = Opener(b'{"result": [{"id": "b-worker"}, {"id": "a-worker"}]}')
        with patch("script_intake.no_redirect_opener", return_value=opener):
            self.assertEqual(boundary.listed_workers(ACCOUNT, TOKEN), ["a-worker", "b-worker"])
        self.assertEqual(opener.requests[0].get_header("Authorization"), f"Bearer {TOKEN}")
        for body in (b"{}", b'{"result": [{"id": "bad name"}]}', b"not json"):
            with self.subTest(body=body), patch("script_intake.no_redirect_opener", return_value=Opener(body)), \
                    self.assertRaises(boundary.Refused):
                boundary.listed_workers(ACCOUNT, TOKEN)

    def test_a_network_error_reading_containers_does_not_fail_the_check(self):
        env = {"CLOUDFLARE_ACCOUNT_ID": ACCOUNT, "CLOUDFLARE_API_TOKEN": TOKEN}
        with patch.dict("os.environ", env, clear=True), patch.object(boundary, "probe", answers()), \
                patch.object(boundary, "containers_read_status", side_effect=boundary.Refused("down")), \
                redirect_stdout(io.StringIO()) as out:
            self.assertEqual(boundary.main(), 0)
        self.assertIn('"residual_containers_applications_read": null', out.getvalue())

    def test_a_malformed_probe_token_is_refused(self):
        env = {"CLOUDFLARE_ACCOUNT_ID": ACCOUNT, "CLOUDFLARE_API_TOKEN": TOKEN,
               "PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN": "bad token\n"}
        with patch.dict("os.environ", env, clear=True), redirect_stderr(io.StringIO()):
            self.assertEqual(boundary.main(), 1)

    def test_http_protocol_errors_are_a_refusal(self):
        import http.client

        class Opener:
            def open(self, *args, **kwargs):
                raise http.client.IncompleteRead(b"")

        with patch("script_intake.no_redirect_opener", return_value=Opener()), self.assertRaises(boundary.Refused):
            boundary.probe(ACCOUNT, TOKEN, "two-bot-next-production", False)

    def test_unreachable_cloudflare_is_a_refusal(self):
        class Opener:
            def open(self, *args, **kwargs):
                raise urllib.error.URLError("down")

        with patch("urllib.request.build_opener", return_value=Opener()), self.assertRaises(boundary.Refused):
            boundary.probe(ACCOUNT, TOKEN, "two-bot-next-production", False)

    def test_main_needs_a_plain_account_and_token_and_reports_names_only(self):
        for env in ({}, {"CLOUDFLARE_ACCOUNT_ID": ACCOUNT, "CLOUDFLARE_API_TOKEN": TOKEN + "\n"},
                    {"CLOUDFLARE_ACCOUNT_ID": "x", "CLOUDFLARE_API_TOKEN": TOKEN}):
            with self.subTest(env=env), patch.dict("os.environ", env, clear=True), redirect_stderr(io.StringIO()):
                self.assertEqual(boundary.main(), 1)
        env = {"CLOUDFLARE_ACCOUNT_ID": ACCOUNT, "CLOUDFLARE_API_TOKEN": TOKEN}
        out = io.StringIO()
        with patch.dict("os.environ", env, clear=True), patch.object(boundary, "probe", answers()), \
                patch.object(boundary, "containers_read_status", return_value=200), redirect_stdout(out):
            self.assertEqual(boundary.main(), 0)
        self.assertNotIn(TOKEN, out.getvalue())
        self.assertNotIn(ACCOUNT, out.getvalue())
        self.assertIn('"residual_containers_applications_read": 200', out.getvalue())
        with patch.dict("os.environ", env, clear=True), patch.object(boundary, "probe", answers(production=200)), \
                patch.object(boundary, "containers_read_status", return_value=200), redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            self.assertEqual(boundary.main(), 1)


if __name__ == "__main__":
    unittest.main()
