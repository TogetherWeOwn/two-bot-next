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

    def test_passing_suites_run_every_test_once(self):
        for module in ("test_a", "test_b"):
            self.write(module, "\n".join(f" def test_{i}(self): pass" for i in range(5)))
        result = self.run_suites()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "all 10 tests passed\n")
        result = self.run_suites("--verbose")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("all 10 tests passed", result.stdout)
        for module in ("test_a", "test_b"):
            for i in range(5):
                self.assertEqual(result.stdout.count(f"test_{i} ({module}.Case.test_{i}) ... ok"), 1)

    def test_suites_can_import_from_the_current_directory(self):
        # As under `python3 -m unittest discover`: imports resolve from the cwd.
        (Path(self.temp.name) / "helper_pkg.py").write_text("VALUE = 7\n")
        (self.suites / "test_a.py").write_text(
            "import unittest\nimport helper_pkg\nclass Case(unittest.TestCase):\n"
            " def test_import(self): self.assertEqual(helper_pkg.VALUE, 7)\n")
        result = self.run_suites()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_one_failing_test_fails_the_run(self):
        self.write("test_a", " def test_bad(self): self.fail('boom')")
        self.write("test_b", " def test_ok(self): print('passing output')")
        result = self.run_suites()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout.splitlines()[0], "::error::unittest worker failure (1/2 workers: 0)")
        self.assertIn("AssertionError: boom", result.stdout)
        self.assertEqual(result.stdout.count("AssertionError: boom"), 1)
        self.assertNotIn("passing output", result.stdout)

    def test_import_error_fails_closed(self):
        self.write("test_a", " def test_ok(self): pass")
        (self.suites / "test_broken.py").write_text("raise RuntimeError('cannot import')\n")
        result = self.run_suites()
        self.assertEqual(result.returncode, 1)
        self.assertIn("::error::", result.stdout)

    def test_no_tests_fails_closed(self):
        self.write("test_a", " pass")
        self.assertEqual(self.run_suites().returncode, 1)

    def test_excluded_module_does_not_run(self):
        self.write("test_a", " def test_ok(self): pass")
        self.write("test_skipme", " def test_bad(self): self.fail('excluded module ran')")
        result = self.run_suites("--exclude-module", "test_skipme")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("excluded module ran", result.stdout)

    def test_early_successful_exit_without_receipt_fails_closed(self):
        # The worker prints a matching summary, then exits 0 before finishing.
        self.write("test_a", " def test_a(self): pass\n def test_b(self):\n"
                             "  import os, sys; print('Ran 1 test in 0.001s'); sys.stdout.flush(); os._exit(0)")
        result = self.run_suites()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("no receipt", result.stdout)

    def test_load_tests_instances_run_as_discovered(self):
        # A load_tests hook can configure instances that an id reload would lose.
        (self.suites / "test_hook.py").write_text(
            "import unittest\nclass Case(unittest.TestCase):\n"
            " flag = False\n def test_flag(self): self.assertFalse(self.flag, 'configured instance ran')\n"
            "def load_tests(loader, tests, pattern):\n"
            " case = Case('test_flag'); case.flag = True\n return unittest.TestSuite([case])\n")
        result = self.run_suites()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("configured instance ran", result.stdout)

    def test_custom_suite_run_keeps_its_behavior(self):
        (self.suites / "test_custom.py").write_text(
            "import unittest\nclass Case(unittest.TestCase):\n def test_ok(self): pass\n"
            "class Strict(unittest.TestSuite):\n def run(self, result, debug=False):\n"
            "  result.addFailure(Case('test_ok'), (AssertionError, AssertionError('suite check'), None))\n"
            "  return super().run(result, debug)\n"
            "def load_tests(loader, tests, pattern):\n return Strict([Case('test_ok')])\n")
        self.write("test_a", " def test_ok(self): pass")
        result = self.run_suites("--verbose")
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("running in one worker", result.stdout)
        self.assertIn("suite check", result.stdout)

    def test_worker_refuses_a_suite_that_turned_custom(self):
        # Same ids in parent and worker, but only the worker gets a custom suite.
        (self.suites / "test_flip.py").write_text(
            "import os, unittest\nclass Case(unittest.TestCase):\n def test_a(self): pass\n def test_b(self): pass\n"
            "class Strict(unittest.TestSuite):\n pass\n"
            "def load_tests(loader, tests, pattern):\n"
            " return Strict(tests) if '--worker' in __import__('sys').argv else tests\n")
        result = self.run_suites()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("different suite", result.stdout)

    def test_class_and_module_fixtures_stay_in_one_worker(self):
        # tearDownClass checks state that both methods build together.
        (self.suites / "test_fixture.py").write_text(
            "import unittest\nclass Case(unittest.TestCase):\n seen = []\n"
            " def test_a(self): self.seen.append('a')\n def test_b(self): self.seen.append('b')\n"
            " @classmethod\n def tearDownClass(cls): assert cls.seen == ['a', 'b'], 'class fixture split'\n")
        (self.suites / "test_modfix.py").write_text(  # module fixture across two classes
            "import unittest\nseen = []\ndef tearDownModule(): assert seen == ['c', 'd'], 'module fixture split'\n"
            "class C(unittest.TestCase):\n def test_c(self): seen.append('c')\n"
            "class D(unittest.TestCase):\n def test_d(self): seen.append('d')\n")
        (self.suites / "test_static.py").write_text(  # a static setUpClass override
            "import unittest\nclass S(unittest.TestCase):\n setUpClass = staticmethod(lambda: None)\n def test_s(self): pass\n")
        result = self.run_suites()
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_skips_at_import_and_in_fixtures_count_as_passed(self):
        (self.suites / "test_importskip.py").write_text(
            "import unittest\nraise unittest.SkipTest('optional dependency missing')\n")
        (self.suites / "test_classskip.py").write_text(
            "import unittest\nclass C(unittest.TestCase):\n"
            " @classmethod\n def setUpClass(cls): raise unittest.SkipTest('no service')\n"
            " def test_a(self): self.fail('ran behind a skipped fixture')\n"
            " def test_b(self): self.fail('ran behind a skipped fixture')\n")
        (self.suites / "test_modskip.py").write_text(
            "import unittest\ndef setUpModule(): raise unittest.SkipTest('no service')\n"
            "class C(unittest.TestCase):\n def test_c(self): self.fail('ran behind a skipped module')\n"
            "class D(unittest.TestCase):\n def test_d(self): self.fail('ran behind a skipped module')\n")
        self.write("test_ok", " def test_ok(self): pass")
        result = self.run_suites("--verbose")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("all 6 tests passed", result.stdout)
        self.assertNotIn("ran behind", result.stdout)

    def test_a_skipped_fixture_in_a_single_worker_run_counts_its_tests(self):
        # One worker (-j 1) runs the discovered suite as is, with the same accounting.
        (self.suites / "test_classskip.py").write_text(
            "import unittest\nclass C(unittest.TestCase):\n"
            " @classmethod\n def setUpClass(cls): raise unittest.SkipTest('no service')\n"
            " def test_a(self): pass\n")
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "-s", "suites", "-j", "1"], cwd=self.temp.name,
            capture_output=True, text=True, timeout=60, env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "all 1 tests passed\n")

    def test_worker_refuses_a_different_suite(self):
        self.write("test_a", " def test_ok(self): pass")
        result = subprocess.run([sys.executable, str(SCRIPT), "-s", "suites", "-j", "1", "--worker", "0",
                                 "--expect", "0" * 64], cwd=self.temp.name, capture_output=True,
                                text=True, timeout=60)
        self.assertEqual(result.returncode, 1)
        self.assertIn("different suite", result.stdout)


if __name__ == "__main__":
    unittest.main()
