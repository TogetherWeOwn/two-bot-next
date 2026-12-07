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

    def test_receipt_derives_a_ray_only_from_a_ray_shaped_ref(self):
        fields = receipt.correlation_fields
        self.assertEqual(fields("RAY0000000ABCDE0123ABCDE45")["ray_id_for_trace_lookup"], "abcde0123abcde45")
        self.assertIsNone(fields(None)["card_ref"])
        code, stdout, stderr = self.run_receipt(card_ref="synthetic-sensitive-input")
        self.assertEqual((code, stdout), (1, ""))
        self.assertNotIn("synthetic-sensitive-input", stderr)

if __name__ == "__main__":
    unittest.main()
