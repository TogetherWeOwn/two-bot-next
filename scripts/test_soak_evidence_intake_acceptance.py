"""Intake bounds for soak_evidence: caps refuse before parsing, valid logs unchanged.

Offline only: temp files; no network, no staging, no host.

Run: PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_soak_evidence_intake_acceptance.py' -v
"""

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import soak_evidence as cli

ROOT = Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "scripts/fixtures/soak_evidence_sample.jsonl"
EXPECTED = ROOT / "scripts/fixtures/soak_evidence_sample.summary.json"

CLEAN_LOG = (
    '{"ts": "2026-09-20T00:00:01Z", "event": "connect", "session": "a"}\n'
    '{"ts": "2026-09-20T00:00:02Z", "event": "dispatch", "session": "a", "seq": 1}\n'
    '{"ts": "2026-09-20T00:00:03Z", "event": "dispatch", "session": "a", "seq": 2}\n'
)

def scratch_dir():
    return (os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR")
            or os.environ.get("PAPERCLIP_SCRATCH_DIR")
            or os.environ.get("RUNNER_TEMP"))

def run_main(argv):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = cli.main(argv)
    return code, out.getvalue(), err.getvalue()

def write_tmp(directory, name, data):
    path = Path(directory) / name
    if isinstance(data, str):
        path.write_text(data, encoding="utf-8")
    else:
        path.write_bytes(data)
    return str(path)

class SoakIntakeAcceptanceTests(unittest.TestCase):

    def assert_invalid(self, path_argv, code):
        code_out, out, err = run_main(path_argv)
        self.assertEqual(code_out, 2)
        self.assertEqual(err, "")
        verdict = json.loads(out)
        self.assertEqual(verdict["verdict"], "INVALID")
        self.assertEqual(verdict["code"], code)
        self.assertTrue(verdict["next_action"].strip())
        self.assertNotIn("\n", verdict["next_action"])
        self.assertNotIn("Traceback", out + err)
        return verdict

    def test_oversize_log_refuses_before_json_decode(self):
        with tempfile.TemporaryDirectory(dir=scratch_dir()) as directory:
            line = b"x" * cli.MAX_LINE_BYTES + b"\n"
            raw = line * (cli.MAX_INPUT_BYTES // len(line) + 1)
            path = write_tmp(directory, "big.jsonl", raw)
            with mock.patch.object(cli, "summarize",
                                   side_effect=AssertionError("over-cap log must not be parsed")):
                self.assert_invalid([path], "input_too_large")

    def test_missing_path_refuses_without_traceback(self):
        with tempfile.TemporaryDirectory(dir=scratch_dir()) as directory:
            self.assert_invalid([str(Path(directory) / "no-such.jsonl")], "unreadable_input")

    def test_redeploy_gap_flood_truncates_but_keeps_max(self):
        # Direct summarize: 10025 gaps need 20051 lines, which the CLI byte
        # cap already refuses; the stored-list cap is the library backstop.
        from datetime import datetime, timedelta, timezone
        base = datetime(2026, 9, 20, tzinfo=timezone.utc)
        lines = []
        stamp = base
        # Alternate disconnect/connect: every pair closes one gap.
        lines.append(json.dumps({"ts": stamp.isoformat(), "event": "connect", "session": "a"}))
        stamp += timedelta(seconds=1)
        for index in range(cli.MAX_REDEPLOY_GAPS + 25):
            lines.append(json.dumps({"ts": stamp.isoformat(), "event": "disconnect"}))
            # Only a dropped gap breaches the budget; max-over-stored would
            # wrongly report 2 seconds and PASS.
            stamp += timedelta(seconds=120 if index == cli.MAX_REDEPLOY_GAPS + 24 else 2)
            lines.append(json.dumps({"ts": stamp.isoformat(), "event": "connect", "session": "a"}))
            stamp += timedelta(seconds=1)
        lines.append(json.dumps({"ts": stamp.isoformat(), "event": "dispatch",
                                 "session": "a", "seq": 1}))
        summary = cli.summarize(io.StringIO("\n".join(lines) + "\n"))
        self.assertEqual(summary["verdict"], "NEEDS WORK")
        self.assertEqual(len(summary["redeploy_gaps_s"]), cli.MAX_REDEPLOY_GAPS)
        self.assertTrue(summary["truncated"])
        self.assertEqual(max(summary["redeploy_gaps_s"]), 2.0)
        self.assertEqual(summary["unknown_intervals"], [])
        self.assertEqual(summary["dispatches"], 1)
        # Only the dropped gap can cause this breach.
        self.assertEqual(summary["max_redeploy_gap_s"], 120.0)

    def test_invalid_utf8_line_is_unknown_not_a_crash(self):
        with tempfile.TemporaryDirectory(dir=scratch_dir()) as directory:
            raw = (CLEAN_LOG.splitlines()[0] + "\n").encode() + b"\xff\xfe not utf-8\n"
            raw += (CLEAN_LOG.splitlines()[1] + "\n").encode()
            path = write_tmp(directory, "binary.jsonl", raw)
            code, out, err = run_main([path])
            self.assertEqual(code, 1)
            self.assertEqual(err, "")
            self.assertNotIn("Traceback", out)
            summary = json.loads(out)
            self.assertEqual(summary["verdict"], "NEEDS WORK")
            self.assertEqual(len(summary["unknown_intervals"]), 1)
            self.assertEqual(summary["dispatches"], 1)

if __name__ == "__main__":
    unittest.main()
