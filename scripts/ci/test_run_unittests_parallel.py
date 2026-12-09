"""Offline contracts for the parallel source-level unittest runner."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/ci/run_unittests_parallel.py"
SPEC = importlib.util.spec_from_file_location("run_unittests_parallel", SCRIPT)
runner = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(runner)

CASE = "import unittest\nclass Case(unittest.TestCase):\n{}\n"

class DealTests(unittest.TestCase):
    def test_every_test_goes_to_exactly_one_worker(self):
        tests = [unittest.FunctionTestCase(lambda: None) for _ in range(23)]
        for jobs in (1, 4, 23, 40):
            with self.subTest(jobs=jobs):
                groups = runner.deal(tests, jobs)
                self.assertEqual(sorted(map(id, sum(groups, []))), sorted(map(id, tests)))
                self.assertTrue(all(groups))
                self.assertEqual(len(groups), min(jobs, len(tests)))
                self.assertLessEqual(max(map(len, groups)) - min(map(len, groups)), 1)
                self.assertEqual(groups, runner.deal(tests, len(groups)))

class RunnerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.suites = Path(self.temp.name, "suites")
        self.suites.mkdir()

    def write(self, module, body):
        (self.suites / f"{module}.py").write_text(CASE.format(body))

    def run_suites(self, *extra):
        return subprocess.run([sys.executable, str(SCRIPT), "-s", "suites", "-j", "3", *extra],
                              cwd=self.temp.name, capture_output=True, text=True, timeout=60,
                              env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"))

    def test_import_error_fails_closed(self):
        self.write("test_a", " def test_ok(self): pass")
        (self.suites / "test_broken.py").write_text("raise RuntimeError('cannot import')\n")
        result = self.run_suites()
        self.assertEqual(result.returncode, 1)
        self.assertIn("::error::", result.stdout)

    def test_no_tests_fails_closed(self):
        self.write("test_a", " pass")
        self.assertEqual(self.run_suites().returncode, 1)

    def test_early_successful_exit_without_receipt_fails_closed(self):
        # The worker prints a matching summary, then exits 0 before finishing.
        self.write("test_a", " def test_a(self): pass\n def test_b(self):\n"
                             "  import os, sys; print('Ran 1 test in 0.001s'); sys.stdout.flush(); os._exit(0)")
        result = self.run_suites()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("no receipt", result.stdout)

if __name__ == "__main__":
    unittest.main()
