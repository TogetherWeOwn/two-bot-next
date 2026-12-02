"""Offline contracts for partitioned coverage sweeps.

Covers the libtest partition runner (scripts/ci/coverage_partition.py) and the
merge's matrix check for partition tokens.
"""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[2]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


runner = load("coverage_partition", "scripts/ci/coverage_partition.py")
merge = load("merge_coverage_shards", "scripts/ci/merge-coverage-shards.py")

# A libtest stand-in: --list/--format=terse, --exact, --ignored, substring
# --skip and positional filters, with each executed test appended to $FAKE_LOG.
FAKE_LIBTEST = textwrap.dedent('''\
    #!/usr/bin/env python3
    import os, sys
    TESTS = {"a::one": False, "a::two": False, "a::two_more": False,
             "b::three": False, "b::four": False, "db::slow": True, "db::slower": True}
    args, filters, skips = sys.argv[1:], [], []
    flags = set()
    i = 0
    while i < len(args):
        arg = args[i]
        if arg == "--skip":
            skips.append(args[i + 1]); i += 2; continue
        if arg.startswith("--"):
            flags.add(arg.split("=")[0])
        else:
            filters.append(arg)
        i += 1
    exact = "--exact" in flags
    hit = lambda name, f: name == f if exact else f in name
    names = [n for n in sorted(TESTS)
             if (not filters or any(hit(n, f) for f in filters))
             and not any(hit(n, s) for s in skips)]
    if "--ignored" in flags:
        names = [n for n in names if TESTS[n]]
    if "--list" in flags:
        for n in names:
            print(f"{n}: test")
        sys.exit(0)
    with open(os.environ["FAKE_LOG"], "a") as log:
        for n in names:
            if TESTS[n] and "--ignored" not in flags:
                continue
            log.write(n + "\\n")
    sys.exit(int(os.environ.get("FAKE_EXIT", "0")))
''')


class RunnerUnitTests(unittest.TestCase):
    def test_parse_partition_accepts_only_k_of_n(self):
        self.assertEqual(runner.parse_partition("0/1"), (0, 1))
        self.assertEqual(runner.parse_partition("5/6"), (5, 6))
        for bad in ("6/6", "1/0", "-1/2", "01/2", "1/02", "1", "a/b", " 1/2", "1/2 "):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                runner.parse_partition(bad)

    def test_parse_list_fails_closed_on_unknown_lines_and_duplicates(self):
        self.assertEqual(runner.parse_list("b: test\n\na: test\nc: benchmark\n"), ["a", "b", "c"])
        for bad in ("a: test\nrunning 1 test\n", "a: test\na: test\n", "a\n"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                runner.parse_list(bad)

    def test_partitions_are_disjoint_and_complete(self):
        names = [f"m{i % 7}::t{i}" for i in range(53)]
        for count in (1, 2, 5, 6, 60):
            with self.subTest(count=count):
                parts = [runner.select(names, k, count) for k in range(count)]
                flat = [name for part in parts for name in part]
                self.assertEqual(sorted(flat), sorted(names))
                self.assertEqual(len(flat), len(set(flat)))
                self.assertLessEqual(max(map(len, parts)) - min(map(len, parts)), 1)
        self.assertEqual(runner.select(reversed(names), 1, 6), runner.select(names, 1, 6))


class RunnerExecutionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.binary = Path(self.temp.name, "fake-libtest")
        self.binary.write_text(FAKE_LIBTEST)
        self.binary.chmod(0o755)
        self.log = Path(self.temp.name, "ran.log")

    def run_runner(self, partition, *args, inner="", fake_exit="0"):
        env = dict(os.environ, FAKE_LOG=str(self.log), FAKE_EXIT=fake_exit,
                   TWO_COV_PARTITION=partition, TWO_COV_INNER_RUNNER=inner)
        return subprocess.run([sys.executable, str(ROOT / "scripts/ci/coverage_partition.py"),
                               str(self.binary), *args], env=env, capture_output=True,
                              text=True, timeout=60)

    def ran(self):
        text = self.log.read_text() if self.log.exists() else ""
        self.log.unlink(missing_ok=True)
        return text.split()

    def test_union_of_partitions_equals_the_unpartitioned_run(self):
        for args in ([], ["--skip", "two"], ["--ignored", "--test-threads=1"],
                     ["--ignored", "--skip", "slower"]):
            with self.subTest(args=args):
                whole = self.run_runner("", *args)
                self.assertEqual(whole.returncode, 0, whole.stderr)
                expected = self.ran()
                self.assertTrue(expected)
                union = []
                for k in range(3):
                    part = self.run_runner(f"{k}/3", *args)
                    self.assertEqual(part.returncode, 0, part.stderr)
                    self.assertIn(f"coverage partition {k}/3: fake-libtest:", part.stderr)
                    union.extend(self.ran())
                self.assertEqual(sorted(union), sorted(expected))

    def test_substring_skip_still_applies_before_exact_selection(self):
        # "two" skips a::two and a::two_more; exact filters must not revive them.
        for k in range(2):
            self.assertEqual(self.run_runner(f"{k}/2", "--skip", "two").returncode, 0)
            self.assertFalse({"a::two", "a::two_more"} & set(self.ran()))

    def test_empty_partition_runs_nothing_and_succeeds(self):
        result = self.run_runner("5/6", "--ignored")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("0 of 2 listed tests", result.stderr)
        self.assertEqual(self.ran(), [])

    def test_exit_status_reaches_cargo(self):
        self.assertEqual(self.run_runner("0/2", fake_exit="101").returncode, 101)
        self.assertEqual(self.run_runner("", fake_exit="101").returncode, 101)

    def test_malformed_partition_fails_closed_without_running(self):
        result = self.run_runner("2/2")
        self.assertEqual(result.returncode, 1)
        self.assertIn("::error::coverage partition 2/2", result.stderr)
        self.assertEqual(self.ran(), [])

    def test_inner_runner_wraps_listing_and_run(self):
        wrapper = Path(self.temp.name, "wrap")
        trace = Path(self.temp.name, "wrap.log")
        wrapper.write_text(f'#!/bin/sh\necho wrapped >> "{trace}"\nexec "$@"\n')
        wrapper.chmod(0o755)
        result = self.run_runner("0/2", inner=f"{wrapper}")
        self.assertEqual(result.returncode, 0, result.stderr)
        # Listing, the exact re-listing and the run all go through the wrapper.
        self.assertEqual(trace.read_text().split(), ["wrapped"] * 3)
        self.assertTrue(self.ran())

    def test_selection_mismatch_fails_closed(self):
        original = runner.listing
        calls = []

        def drifting(command):
            calls.append(command)
            return ["a"] if len(calls) > 1 else ["a", "b"]
        runner.listing = drifting
        self.addCleanup(setattr, runner, "listing", original)
        with self.assertRaisesRegex(ValueError, "different set"):
            runner.plan(["bin"], 1, 2)


class MergeMatrixTests(unittest.TestCase):
    def test_rejects_missing_duplicate_or_malformed_partitions(self):
        merge.check_leg_tokens(["sweep-ignored:0/2 a", "sweep-ignored:1/2 b"])
        merge.check_leg_tokens(["sweep-ignored a", "b"])
        for shards in (["sweep-ignored:0/2"],
                       ["sweep-ignored:0/2", "sweep-ignored:0/2", "sweep-ignored:1/2"],
                       ["sweep-ignored:0/2", "sweep-ignored:1/3"],
                       ["sweep-ignored:0/2 sweep-ignored", "sweep-ignored:1/2"],
                       ["sweep-ignored:2/2", "sweep-ignored:1/2"],
                       ["sweep-ignored:x/2"], [":0/1"], ["a", "a"]):
            with self.subTest(shards=shards), self.assertRaises(ValueError):
                merge.check_leg_tokens(shards)


if __name__ == "__main__":
    unittest.main()
