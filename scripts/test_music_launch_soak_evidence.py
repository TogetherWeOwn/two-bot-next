#!/usr/bin/env python3
"""Offline acceptance tests for the evidence collected during the Music launch watch."""

import contextlib
import io
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import tomllib
import unittest
from unittest import mock

import music_launch_receipt as receipt

HERE = Path(__file__).parent
SHA = "a" * 40
VERSION = "11111111-2222-4333-8444-555555555555"


class MusicLaunchReceiptTest(unittest.TestCase):
    fixtures = HERE / "fixtures/music-launch"
    deploy_log = (fixtures / "deploy.txt").read_text(encoding="utf-8")
    public_settings = fixtures / "public-settings.json"

    def run_receipt(self, log=deploy_log, card_ref="01ARZ3NDEKTSV4RRFFQ69G5FAV", settings=public_settings):
        stdout, stderr = io.StringIO(), io.StringIO()
        with mock.patch("sys.stdin", io.StringIO(log)), contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = receipt.main([
                "--run-id", "42", "--job-id", "43", "--sha", SHA,
                "--public-settings", str(settings), "--card-ref", card_ref,
            ])
        return code, stdout.getvalue(), stderr.getvalue()

    def test_receipt_records_both_serving_versions_and_card_fields(self):
        code, stdout, stderr = self.run_receipt()
        self.assertEqual((code, stderr), (0, ""))
        result = json.loads(stdout)
        self.assertTrue(result["deploy_job"].endswith("/runs/42/job/43"))
        self.assertEqual(result["source_sha"], SHA)
        self.assertEqual(result["public_worker"]["version_id"], "66666666-7777-4888-8999-000000000000")
        committed = tomllib.loads((HERE.parent / "wrangler/music.wrangler.toml").read_text(encoding="utf-8"))
        self.assertEqual(result["public_worker"]["observability"], committed["env"]["production"]["observability"])
        self.assertEqual(result["private_relay"], {
            "name": "two-music-followups-production", "version_id": VERSION, "telemetry_readback": "disabled",
        })
        self.assertEqual(result["card_correlation_fields"], {
            "card_ref": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "response_header": "x-request-id",
            "log_event": "music_interaction_refused",
            "log_request_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "followup_failure_event": "music_followup_failed",
            "ray_id_for_trace_lookup": None,
        })

    def test_receipt_requires_the_production_readback_and_matching_sha(self):
        relay, public = self.deploy_log.splitlines(keepends=True)
        for log in (
            relay, public, relay + public + public,
            relay.replace(" with telemetry disabled", "") + public,
            relay.replace("music production", "music staging") + public,
            relay + public.replace(SHA, "b" * 40),
            relay + public.replace("66666666-7777-4888-8999-000000000000", VERSION),
        ):
            with self.subTest(log=log):
                code, stdout, stderr = self.run_receipt(log)
                self.assertEqual((code, stdout), (1, ""))
                self.assertIn("Music receipt refused", stderr)

    def test_receipt_projects_public_settings_and_rejects_drift(self):
        settings = json.loads(self.public_settings.read_text(encoding="utf-8"))
        project = receipt.project_settings
        expected = receipt.PUBLIC_SETTINGS
        self.assertEqual(project(settings | {"irrelevant": "ignored"}, expected), settings)
        for changed in (
            None, {}, settings | {"redact_query_string": False}, settings | {"enabled": 1},
            settings | {"logs": settings["logs"] | {"head_sampling_rate": True}},
            settings | {"traces": {"enabled": True, "head_sampling_rate": 1}},
        ):
            with self.subTest(changed=changed), self.assertRaises(receipt.InvalidEvidence):
                project(changed, expected)

    def test_receipt_derives_a_ray_only_from_a_ray_shaped_ref(self):
        fields = receipt.correlation_fields
        self.assertEqual(fields("RAY0000000ABCDE0123ABCDE45")["ray_id_for_trace_lookup"], "abcde0123abcde45")
        self.assertIsNone(fields(None)["card_ref"])
        code, stdout, stderr = self.run_receipt(card_ref="synthetic-sensitive-input")
        self.assertEqual((code, stdout), (1, ""))
        self.assertNotIn("synthetic-sensitive-input", stderr)

    def test_receipt_refuses_duplicate_or_oversized_settings(self):
        raw = self.public_settings.read_bytes()
        with TemporaryDirectory() as scratch:
            path = Path(scratch) / "settings.json"
            for malformed in (b'{"enabled":false,' + raw[1:], raw + b" " * 65536):
                path.write_bytes(malformed)
                code, stdout, stderr = self.run_receipt(settings=path)
                self.assertEqual((code, stdout), (1, ""))
                self.assertIn("Music receipt refused", stderr)


if __name__ == "__main__":
    unittest.main()
