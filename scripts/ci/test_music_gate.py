"""Behavior of the Phase 4c join gate (music_gate.py) that deploy-music-staging.yml applies."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

GATE = Path(__file__).with_name("music_gate.py")
DELIVERED = {"status": "200", "self_deaf": True, "opus_frames_sent": 55, "close_4017": 0, "media_datagrams": 0,
             "stop_confirmed": True}
# Failure receipts: before connecting the counters are zero; after, they are null.
FAILED = {**DELIVERED, "status": "503", "opus_frames_sent": 0}
UNMEASURED = {**FAILED, "close_4017": None, "media_datagrams": None}
HEARD = {"ok": True, "failure": None, "media_datagrams": 2750, "close_4017": 0}


def gate(receipts, joins=50, listener="", result=HEARD):
    lines = "".join(json.dumps(receipt) + "\n" for receipt in receipts)
    with tempfile.TemporaryDirectory() as scratch:
        path = Path(scratch, "listener")
        path.write_text(listener + json.dumps({"listener": result}) + "\n" if result is not None else listener)
        result = subprocess.run([sys.executable, str(GATE), str(joins), str(path)], input=lines, capture_output=True,
                                text=True, timeout=30)
    summary = json.loads(result.stdout)
    if (result.returncode == 0) != summary["pass"]:
        raise AssertionError(result)
    return summary["pass"]


class MusicGateTests(unittest.TestCase):
    def test_one_measured_miss_passes_but_two_misses_4017_or_media_fail(self):
        self.assertTrue(gate([DELIVERED] * 50))
        self.assertTrue(gate([DELIVERED] * 49 + [FAILED]))
        self.assertFalse(gate([DELIVERED] * 48 + [FAILED] * 2))
        self.assertFalse(gate([DELIVERED] * 49 + [{**FAILED, "close_4017": 1}]))
        self.assertFalse(gate([DELIVERED] * 49 + [{**DELIVERED, "media_datagrams": 1}]))

    def test_missing_or_invalid_evidence_fails(self):
        for evidence in [{"status": "000"}, {**FAILED, "close_4017": None}, {**FAILED, "media_datagrams": -1},
                         {**FAILED, "media_datagrams": 0.5}, {**FAILED, "close_4017": "0"}, {**FAILED, "close_4017": False}, {**FAILED, "stop_confirmed": False}]:
            with self.subTest(evidence=evidence):
                self.assertFalse(gate([DELIVERED] * 49 + [evidence]))

    def test_a_miss_without_counters_fails_because_4017_and_media_are_unknown(self):
        self.assertFalse(gate([DELIVERED] * 49 + [UNMEASURED]))

    def test_every_attempt_must_be_recorded(self):
        self.assertFalse(gate([DELIVERED] * 49))
        self.assertFalse(gate([DELIVERED] * 50 + [FAILED]))
        self.assertTrue(gate([DELIVERED], joins=1))

    def test_the_listener_must_stay_and_hear_the_player(self):
        # Its tracing lines come first; only its last line is the result.
        self.assertTrue(gate([DELIVERED], joins=1, listener='{"level":"INFO"}\n'))
        for result in [None, {**HEARD, "ok": False, "failure": "Gateway"}, {**HEARD, "media_datagrams": 0},
                       {**HEARD, "media_datagrams": None}, {**HEARD, "close_4017": 1}, {**HEARD, "close_4017": False}, {}]:
            with self.subTest(result=result):
                self.assertFalse(gate([DELIVERED] * 50, result=result))


if __name__ == "__main__":
    unittest.main()
