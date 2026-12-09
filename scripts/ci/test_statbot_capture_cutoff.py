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

    def test_excludes_every_capture_millisecond_sequence(self):
        previous_millisecond_last_id = str(CUTOFF - 1)
        receipt = self.receipt(checkpoint=previous_millisecond_last_id)
        for mode in ("preview", "apply"):
            self.assertEqual(receipt[mode]["cursor"], previous_millisecond_last_id)
        for candidate in (CUTOFF, CUTOFF + 1, CUTOFF + 4095, CUTOFF + (1 << 22) - 1, CUTOFF + (1 << 22)):
            with self.subTest(candidate=candidate):
                self.assert_refused("strictly below", checkpoint=str(candidate))
