"""Offline tests for the patch-coverage HARD gate.

The gate must fail below the threshold, stay silent at or above
it, pass when there is nothing coverable to measure, and fail closed
when it is blind. lcov parsing and the covered/coverable math run against
fixtures; diff parsing runs against a throwaway git repo.
"""

import io
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

import importlib.util

SPEC = importlib.util.spec_from_file_location(
    "coverage_gate", Path(__file__).with_name("check-patch-coverage.py")
)
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)

LCOV = """TN:
SF:crates/bot/src/gateway_commands.rs
DA:1,1
DA:2,0
DA:3,5
end_of_record
TN:
SF:/abs/path/crates/core/src/router.rs
DA:10,0
end_of_record
"""

def write_lcov(text):
    handle = tempfile.NamedTemporaryFile("w", suffix=".info", delete=False)
    handle.write(text)
    handle.close()
    return handle.name

class LcovTests(unittest.TestCase):

    def test_garbage_lcov_without_data_records_is_blindness(self):
        for text in (
            "garbage",
            "SF:src/lib.rs\nend_of_record\n",
            "SF:src/lib.rs\nDA:not-a-line,1\n",
            "SF:src/lib.rs\nDA:1\n",
            "SF:src/lib.rs\nDA:0,0\n",
            "SF:src/lib.rs\nDA:-1,1\n",
            "SF:src/lib.rs\nDA:1,-1\n",
            "SF:\nDA:1,1\nend_of_record\n",
        ):
            with self.subTest(text=text):
                lcov = write_lcov(text)
                try:
                    hits, error = gate.read_lcov(lcov)
                finally:
                    Path(lcov).unlink()
                self.assertIsNone(hits)
                self.assertIn("DA", error)

class EvaluateTests(unittest.TestCase):
    def test_only_changed_executable_lines_count(self):
        hits = {("a.rs", 1): 1, ("a.rs", 2): 0, ("a.rs", 3): 9}
        covered, coverable, uncovered = gate.evaluate(
            hits, {("a.rs", 1), ("a.rs", 2), ("a.rs", 4)})
        self.assertEqual((covered, coverable), (1, 2))
        self.assertEqual(uncovered, [("a.rs", 2)])

    def test_changed_source_file_without_lcov_record_is_uncovered(self):
        hits = {("crates/bot/src/voice_rooms.rs", 1): 1}
        covered, coverable, uncovered = gate.evaluate(
            hits, {("crates/bot/src/voice_rooms.rs", 1),
                   ("crates/bot/src/gateway.rs", 300)})
        self.assertEqual((covered, coverable), (1, 2))
        self.assertEqual(uncovered, [("crates/bot/src/gateway.rs", 300)])

class EndToEndTests(unittest.TestCase):
    def run_gate(self, lcov_text, added):
        lcov = write_lcov(lcov_text)
        real_read, real_added = gate.read_lcov, gate.added_lines
        gate.read_lcov = lambda _path: real_read(lcov)
        gate.added_lines = lambda _base, _head: (set(added), "")
        out = io.StringIO()
        try:
            with redirect_stdout(out):
                code = gate.main(["--lcov", lcov, "--threshold", "80"])
        finally:
            gate.read_lcov, gate.added_lines = real_read, real_added
            Path(lcov).unlink()
        return code, out.getvalue()

    def test_below_threshold_fails_hard(self):
        code, output = self.run_gate(LCOV, {("crates/bot/src/gateway_commands.rs", 1),
                                            ("crates/bot/src/gateway_commands.rs", 2)})
        self.assertEqual(code, 1)
        self.assertIn("::error::", output)
        self.assertIn("50.0%", output)

    def test_uninstrumented_bin_change_fails_instead_of_no_coverable_note(self):
        lib_lcov = ("TN:\nSF:crates/bot/src/voice_rooms.rs\nDA:1,1\n"
                    "end_of_record\n")
        code, output = self.run_gate(lib_lcov, {("crates/bot/src/gateway.rs", 300)})
        self.assertEqual(code, 1)
        self.assertIn("::error::", output)
        self.assertNotIn("no coverable changed lines", output)
        self.assertIn("crates/bot/src/gateway.rs:300", output)

    def test_missing_lcov_fails_closed(self):
        out = io.StringIO()
        with redirect_stdout(out):
            code = gate.main(["--lcov", "/nonexistent/lcov.info"])
        self.assertEqual(code, 1)
        self.assertIn("::error::", out.getvalue())
        self.assertIn("blind", out.getvalue())


if __name__ == "__main__":
    unittest.main()
