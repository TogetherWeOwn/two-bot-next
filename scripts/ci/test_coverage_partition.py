"""Offline contracts for the coverage partition runner and the merge's checks."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest
import unittest.mock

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
    args = sys.argv[1:]
    skips = [args[i + 1] for i, arg in enumerate(args) if arg == "--skip"]
    filters = [a for i, a in enumerate(args) if not a.startswith("--") and args[i - 1] != "--skip"]
    flags = {a.split("=")[0] for a in args if a.startswith("--")}
    hit = (lambda n, f: n == f) if "--exact" in flags else (lambda n, f: f in n)
    names = [n for n in sorted(TESTS) if (not filters or any(hit(n, f) for f in filters))
             and not any(hit(n, s) for s in skips) and ("--ignored" not in flags or TESTS[n])]
    if "--list" in flags:
        sys.exit(print("".join(f"{n}: test\\n" for n in names), end=""))
    with open(os.environ["FAKE_LOG"], "a") as log:
        log.writelines(n + "\\n" for n in names if "--ignored" in flags or not TESTS[n])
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

    def run_runner(self, partition, *args, inner="", fake_exit="0", inventory="inventory.tsv"):
        self.inventory = Path(self.temp.name, inventory)
        env = dict(os.environ, FAKE_LOG=str(self.log), FAKE_EXIT=fake_exit,
                   TWO_COV_PARTITION=partition, TWO_COV_INNER_RUNNER=inner,
                   TWO_COV_INVENTORY=str(self.inventory) if inventory else "")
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
                union, records = [], set()
                for k in range(3):
                    part = self.run_runner(f"{k}/3", *args)
                    self.assertEqual(part.returncode, 0, part.stderr)
                    self.assertIn(f"coverage partition {k}/3: fake-libtest:", part.stderr)
                    union.extend(self.ran())
                    records.add(self.inventory.read_text())
                    self.inventory.unlink()
                self.assertEqual(sorted(union), sorted(expected))
                # Every partition records the same inventory line for the binary.
                [record] = records
                self.assertRegex(record, r"^fake-libtest\t\d+\t[0-9a-f]{64}\n$")

    def test_substring_skip_still_applies_before_exact_selection(self):
        # "two" skips a::two and a::two_more; exact filters must not revive them.
        for k in range(2):
            self.assertEqual(self.run_runner(f"{k}/2", "--skip", "two").returncode, 0)
            self.assertFalse({"a::two", "a::two_more"} & set(self.ran()))

    def test_empty_partition_succeeds_and_exit_status_reaches_cargo(self):
        result = self.run_runner("5/6", "--ignored")
        self.assertEqual((result.returncode, self.ran()), (0, []), result.stderr)
        self.assertIn("0 of 2 listed tests", result.stderr)
        self.assertEqual(self.run_runner("0/2", fake_exit="101").returncode, 101)
        self.assertEqual(self.run_runner("", fake_exit="101").returncode, 101)

    def test_malformed_partition_or_missing_inventory_fails_closed_without_running(self):
        for partition, inventory in (("2/2", "inventory.tsv"), ("0/2", "")):
            result = self.run_runner(partition, inventory=inventory)
            self.assertEqual(result.returncode, 1)
            self.assertIn(f"::error::coverage partition {partition}", result.stderr)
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
        lists = iter([["a", "b"], ["a"]])
        with unittest.mock.patch.object(runner, "listing", lambda command: next(lists)), \
                self.assertRaisesRegex(ValueError, "different set"):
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
                       ["sweep-ignored:x/2"], [":0/1"], ["a", "a"],
                       ["sweep-ignored:0/1000000000"]):  # fails before enumerating n
            with self.subTest(shards=shards), self.assertRaises(ValueError):
                merge.check_leg_tokens(shards)


class MergeInventoryTests(unittest.TestCase):
    """Shards bind their sweep inventory; the merge requires one per sweep."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root, cwd, original = Path(temp.name), os.getcwd(), merge.artifact_context
        self.shards = {0: "sweep-ignored:0/2 core-feeds_store", 1: "sweep-ignored:1/2", 2: "core-x"}
        merge.artifact_context = lambda expected: ("ident", self.shards)
        self.addCleanup(setattr, merge, "artifact_context", original)
        (self.root / "artifacts").mkdir()
        os.chdir(self.root / "artifacts")
        self.addCleanup(os.chdir, cwd)

    def bind(self, index, lines):
        inventory = self.root / f"inventory-{index}"
        inventory.mkdir(exist_ok=True)
        if lines is not None:
            (inventory / "sweep-ignored.tsv").write_text(lines)
        Path(f"lcov-shard-{index}.info").write_text(f"SF:a.rs\nDA:{index + 1},1\nend_of_record\n")
        env = {"SHARD_LEGS": self.shards[index], "TWO_COV_INVENTORY_DIR": str(inventory)}
        with unittest.mock.patch.dict(os.environ, env):
            merge.bind_report(index, len(self.shards))

    def test_matching_inventories_merge_and_differing_ones_fail(self):
        for index in self.shards:
            self.bind(index, "bin-a\t3\tx\nbin-b\t1\ty\n")
        self.assertEqual(len(merge.artifact_reports(Path("."), 3)), 3)
        # Shard 1 listed one binary fewer, so its partition could miss tests.
        self.bind(1, "bin-a\t3\tx\n")
        with self.assertRaisesRegex(ValueError, "different test inventories"):
            merge.artifact_reports(Path("."), 3)

    def test_missing_inventory_or_edited_stamp_fails_closed(self):
        with self.assertRaises(OSError):
            self.bind(0, None)
        Path("lcov-shard-0.info").unlink()
        self.bind(1, "bin-a\t3\tx\n")
        stamp = Path("lcov-shard-1.identity")
        stamp.write_text(stamp.read_text().replace('{"sweep-ignored"', '{"sweep-other"'))
        self.shards = {1: self.shards[1]}
        with self.assertRaisesRegex(ValueError, "identity mismatch"):
            merge.artifact_reports(Path("."), 1)


if __name__ == "__main__":
    unittest.main()
