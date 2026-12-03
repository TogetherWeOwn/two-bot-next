"""Behavior of the Phase 4c join gate that deploy-music-staging.yml applies."""

import json
import subprocess
import unittest
from pathlib import Path

GATE = Path(__file__).with_name("music_gate.jq")
DELIVERED = {"status": "200", "self_deaf": True, "opus_frames_sent": 55, "close_4017": 0, "media_datagrams": 0,
             "stop_confirmed": True}
# The worker's failure receipts: a join that failed before connecting still
# measures zero; one that failed after connecting carries null counters.
FAILED = {**DELIVERED, "status": "503", "opus_frames_sent": 0}
UNMEASURED = {**FAILED, "close_4017": None, "media_datagrams": None}


def gate(receipts, joins=50):
    lines = "".join(json.dumps(receipt) + "\n" for receipt in receipts)
    result = subprocess.run(["jq", "-se", "--argjson", "joins", str(joins), "-f", str(GATE)],
                            input=lines, capture_output=True, text=True, timeout=30)
    verdict = result.stdout.strip().splitlines()[-1]
    if (result.returncode == 0) != (verdict == "true"):
        raise AssertionError(result)
    return verdict == "true"


class MusicGateTests(unittest.TestCase):
    def test_one_measured_miss_passes_but_two_misses_4017_or_media_fail(self):
        self.assertTrue(gate([DELIVERED] * 50))
        self.assertTrue(gate([DELIVERED] * 49 + [FAILED]))
        self.assertFalse(gate([DELIVERED] * 48 + [FAILED] * 2))
        self.assertFalse(gate([DELIVERED] * 49 + [{**FAILED, "close_4017": 1}]))
        self.assertFalse(gate([DELIVERED] * 49 + [{**DELIVERED, "media_datagrams": 1}]))

    def test_missing_or_invalid_evidence_fails(self):
        for evidence in [{"status": "000"}, {**FAILED, "close_4017": None}, {**FAILED, "media_datagrams": -1},
                         {**FAILED, "media_datagrams": 0.5}, {**FAILED, "close_4017": "0"}, {**FAILED, "stop_confirmed": False}]:
            with self.subTest(evidence=evidence):
                self.assertFalse(gate([DELIVERED] * 49 + [evidence]))

    def test_a_miss_without_counters_fails_because_4017_and_media_are_unknown(self):
        self.assertFalse(gate([DELIVERED] * 49 + [UNMEASURED]))

    def test_every_attempt_must_be_recorded(self):
        self.assertFalse(gate([DELIVERED] * 49))


if __name__ == "__main__":
    unittest.main()
