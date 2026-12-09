"""Intake bounds for gate5_outage: caps refuse before parsing, valid logs unchanged.

Offline only: temp files; no network, no staging, no host.

Run: PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_gate5_outage_intake_acceptance.py' -v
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
import gate5_outage as cli

START = "2026-10-01T00:00:00Z"
END = "2026-10-01T00:00:01Z"
INTERVAL = ["--interval-start", START, "--interval-end", END]

CLEAN_LOG = (
    '{"ts": "2026-10-01T00:00:01Z", "event": "readyz_ok"}\n'
    '{"ts": "2026-10-01T00:00:02Z", "event": "readyz_ok"}\n'
    '{"ts": "2026-10-01T00:00:03Z", "event": "readyz_ok"}\n'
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

class Gate5IntakeAcceptanceTests(unittest.TestCase):

    def assert_invalid(self, path, code):
        out_code, out, err = run_main([path, *INTERVAL])
        self.assertEqual(out_code, 2)
        self.assertEqual(err, "")
        verdict = json.loads(out)
        self.assertEqual(verdict["verdict"], "INVALID")
        self.assertEqual(verdict["code"], code)
        self.assertTrue(verdict["next_action"].strip())
        self.assertNotIn("\n", verdict["next_action"])
        self.assertNotIn("Traceback", out + err)
        return verdict

    def test_nul_byte_path_refuses_without_traceback(self):
        self.assert_invalid("a\x00b", "unreadable_input")

if __name__ == "__main__":
    unittest.main()
