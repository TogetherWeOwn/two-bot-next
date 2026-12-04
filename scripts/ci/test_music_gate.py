"""Behavior of the Phase 4c join gate (music_gate.py) that deploy-music-staging.yml applies."""

import json
import subprocess
import sys
import unittest
from pathlib import Path

GATE = Path(__file__).with_name("music_gate.py")
DELIVERED = {"self_deaf": True, "opus_frames_sent": 55, "close_4017": 0, "media_datagrams": 0, "stop_confirmed": True}
# Failure receipts: before connecting the counters are zero; after, they are null.
FAILED = {**DELIVERED, "opus_frames_sent": 0}
UNMEASURED = {**FAILED, "close_4017": None, "media_datagrams": None}


def lines(bodies, statuses=None):
    """One workflow line per join, numbered 1..N; a body is a dict or raw text."""
    return [{"join": n, "status": (statuses or {}).get(n, "200" if body is DELIVERED else "503"), "at": "t",
             "body": body if isinstance(body, str) else json.dumps(body)} for n, body in enumerate(bodies, 1)]


def gate(rows, joins=50):
    text = "".join(json.dumps(row) + "\n" for row in rows)
    result = subprocess.run([sys.executable, str(GATE), str(joins)], input=text, capture_output=True, text=True, timeout=30)
    summary = json.loads(result.stdout)
    if (result.returncode == 0) != summary["pass"]:
        raise AssertionError(result)
    return summary["pass"]


class MusicGateTests(unittest.TestCase):
    def test_one_measured_miss_passes_but_two_misses_4017_or_media_fail(self):
        self.assertTrue(gate(lines([DELIVERED] * 50)))
        self.assertTrue(gate(lines([DELIVERED] * 49 + [FAILED])))
        self.assertFalse(gate(lines([DELIVERED] * 48 + [FAILED] * 2)))
        self.assertFalse(gate(lines([DELIVERED] * 49 + [{**FAILED, "close_4017": 1}])))
        self.assertFalse(gate(lines([DELIVERED] * 49 + [{**DELIVERED, "media_datagrams": 1}])))

    def test_missing_malformed_or_partial_evidence_fails(self):
        for body in [UNMEASURED, {**FAILED, "media_datagrams": -1}, {**FAILED, "media_datagrams": 0.5},
                     {**FAILED, "close_4017": "0"}, {**FAILED, "close_4017": False}, {**FAILED, "stop_confirmed": False},
                     {"close_4017": 0, "media_datagrams": 0, "stop_confirmed": True},  # only zero counters
                     {**FAILED, "self_deaf": "true"}, {**FAILED, "opus_frames_sent": True}, "", "not json", "[]",
                     '{"self_deaf":true,"opus_frames_sent":0,"close_4017":1,"close_4017":0,"media_datagrams":0,"stop_confirmed":true}']:
            with self.subTest(body=body):
                self.assertFalse(gate(lines([DELIVERED] * 49 + [body])))
        failed_transfer = lines([DELIVERED] * 49 + [""], {50: "000"})
        self.assertFalse(gate(failed_transfer))

    def test_exactly_one_receipt_per_join(self):
        self.assertFalse(gate(lines([DELIVERED] * 49)))
        self.assertFalse(gate(lines([DELIVERED] * 50 + [FAILED])))
        duplicate = lines([DELIVERED] * 50)
        duplicate[49]["join"] = 49
        self.assertFalse(gate(duplicate))
        for bad in ("50", True, None):
            rows = lines([DELIVERED] * 50)
            rows[49]["join"] = bad
            with self.subTest(join=bad):
                self.assertFalse(gate(rows))
        self.assertTrue(gate(lines([DELIVERED]), joins=1))

    def test_the_join_count_is_bounded(self):
        for joins in ("0", "51", "x"):
            with self.subTest(joins=joins):
                result = subprocess.run([sys.executable, str(GATE), joins], input="", capture_output=True, text=True, timeout=30)
                self.assertNotEqual(result.returncode, 0)


if __name__ == "__main__":
    unittest.main()
