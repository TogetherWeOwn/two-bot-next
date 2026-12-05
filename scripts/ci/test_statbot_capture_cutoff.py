"""Synthetic operator inputs for the offline Statbot cutoff CLI."""

import json
from pathlib import Path
import subprocess
import sys
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "statbot_capture_cutoff.py"
CAPTURE_START = "2026-12-05T10:23:45.678Z"
SOURCE_EVIDENCE_REF = "capture-smoke/run-123"
CUTOFF = 1578718517224538112


class CaptureCutoffTests(unittest.TestCase):
    def invoke(self, capture_start=CAPTURE_START, evidence_ref=SOURCE_EVIDENCE_REF, checkpoint="start"):
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--capture-start-utc", capture_start,
             "--source-evidence-ref", evidence_ref, "--checkpoint", checkpoint],
            capture_output=True, text=True, timeout=5,
        )

    def receipt(self, **kwargs):
        result = self.invoke(**kwargs)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        return json.loads(result.stdout)

    def assert_refused(self, reason, **kwargs):
        result = self.invoke(**kwargs)
        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, "")
        self.assertIn(reason, result.stderr)

    def test_preview_and_apply_share_the_exact_cutoff_and_cursor(self):
        receipt = self.receipt()
        self.assertEqual(receipt, {
            "capture_start_utc": CAPTURE_START,
            "source_evidence_ref": SOURCE_EVIDENCE_REF,
            "before_snowflake": str(CUTOFF),
            "round_trip_utc": CAPTURE_START,
            "preview": {"mode": "dry-run", "before": str(CUTOFF), "cursor": "start"},
            "apply": {"mode": "apply", "before": str(CUTOFF), "cursor": "start"},
        })

    def test_excludes_every_capture_millisecond_sequence(self):
        previous_millisecond_last_id = str(CUTOFF - 1)
        receipt = self.receipt(checkpoint=previous_millisecond_last_id)
        for mode in ("preview", "apply"):
            self.assertEqual(receipt[mode]["cursor"], previous_millisecond_last_id)
        for candidate in (CUTOFF, CUTOFF + 1, CUTOFF + 4095, CUTOFF + (1 << 22) - 1, CUTOFF + (1 << 22)):
            with self.subTest(candidate=candidate):
                self.assert_refused("strictly below", checkpoint=str(candidate))

    def test_normalizes_explicit_utc_to_milliseconds(self):
        for provided, canonical in (
            ("2026-12-05T10:23:45.678000+00:00", CAPTURE_START),
            ("2026-12-05T10:23:45.678000000Z", CAPTURE_START),
            ("2026-12-05T10:23:45.6Z", "2026-12-05T10:23:45.600Z"),
            ("2026-12-05T10:23:45Z", "2026-12-05T10:23:45.000Z"),
        ):
            with self.subTest(provided=provided):
                receipt = self.receipt(capture_start=provided)
                self.assertEqual(receipt["capture_start_utc"], provided)
                self.assertEqual(receipt["round_trip_utc"], canonical)

    def test_rejects_ambiguous_or_unrepresentable_times(self):
        for instant in (
            "2026-12-05", "2026-12-05T10:23:45.678", "2026-12-05 10:23:45.678Z",
            "2026-12-05T10:23:45.678-00:00", "2026-12-05T10:23:45.678+01:00",
            "2026-12-05T10:23:45.6781Z", "2026-12-05T10:23:45.678000001Z", "2026-12-05T10:23:45.678Z\n",
        ):
            with self.subTest(instant=instant):
                self.assert_refused("explicit UTC", capture_start=instant)
        for instant in ("2026-02-29T10:23:45Z", "2026-12-31T23:59:60Z"):
            with self.subTest(instant=instant):
                self.assert_refused("valid calendar instant", capture_start=instant)

    def test_enforces_protected_snowflake_limits(self):
        for instant, expected in (
            ("2015-01-03T18:13:38.580Z", "1000000003768320"),
            ("2154-05-15T07:35:11.103Z", "18446744073705357312"),
        ):
            with self.subTest(instant=instant):
                receipt = self.receipt(capture_start=instant)
                self.assertEqual(receipt["before_snowflake"], expected)
                self.assertEqual(receipt["round_trip_utc"], instant)
        for instant in (
            "2014-12-31T23:59:59.999Z", "2015-01-01T00:00:00Z", "2015-01-03T18:13:38.579Z",
            "2154-05-15T07:35:11.104Z",
        ):
            with self.subTest(instant=instant):
                self.assert_refused("outside the protected Discord snowflake range", capture_start=instant)

    def test_rejects_invalid_checkpoints(self):
        for checkpoint in ("", "resume", "0", "0123456789012345", " 1234567890123456", "１２３４５６７８９０１２３４５６"):
            with self.subTest(checkpoint=checkpoint):
                self.assert_refused("start or a protected Discord snowflake", checkpoint=checkpoint)
        self.assert_refused("outside the protected Discord snowflake range", checkpoint=str(1 << 64))

    def test_requires_an_opaque_evidence_reference(self):
        for ref in ("", "a b", "a\nb", "https://example.invalid/?token=fixture", "a" * 129):
            with self.subTest(ref=ref):
                self.assert_refused("short record identifier", evidence_ref=ref)
