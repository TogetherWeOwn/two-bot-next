"""Each test runs a real libtest binary through coverage_partition.py and reads which tests ran."""

import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("coverage_partition.py")
SOURCE = """
mod a {
    #[test] fn one() {}
    #[test] fn two() {}
    #[test] fn two_more() {}
    #[test] fn two_more_still() {}
}
mod db {
    #[test] #[ignore] fn slow() {}
    #[test] #[ignore = "needs a database"] fn slower() {}
    #[test] fn slow_not_ignored() {}
}
"""
TWOS = ["a::two", "a::two_more", "a::two_more_still"]


class CoveragePartitionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        folder = tempfile.TemporaryDirectory()
        cls.addClassCleanup(folder.cleanup)
        cls.folder = Path(folder.name)
        (cls.folder / "fixture.rs").write_text(SOURCE)
        subprocess.run(["rustc", "--test", "--edition", "2021", "fixture.rs"], cwd=cls.folder, check=True)

    def run_binary(self, partition, *args, inner="", binary=None, **environment):
        inventory = self.folder / "inventory.tsv"
        inventory.unlink(missing_ok=True)
        # The stable toolchain accepts -Z only with RUSTC_BOOTSTRAP.
        env = os.environ | {"RUSTC_BOOTSTRAP": "1", "TWO_COV_PARTITION": partition,
                            "TWO_COV_INVENTORY": str(inventory), "TWO_COV_INNER_RUNNER": inner} | environment
        result = subprocess.run([sys.executable, str(SCRIPT), str(binary or self.folder / "fixture"), *args],
                                env=env, capture_output=True, text=True, timeout=60)
        ran = re.findall(r"^test (\S+) \.\.\. ok$", result.stdout, re.M)
        return result, ran, inventory.read_text() if inventory.exists() else ""

    def assert_partitions_run(self, expected, *args, inner=""):
        """Every partition count runs each expected test once, as the plain binary does."""
        plain, ran, _ = self.run_binary("", *args)
        self.assertEqual((plain.returncode, sorted(ran)), (0, expected), plain.stderr)
        for count in (1, 2, 3, 4):
            union, inventories = [], set()
            for index in range(count):
                with self.subTest(args=args, partition=f"{index}/{count}"):
                    result, ran, inventory = self.run_binary(f"{index}/{count}", *args, inner=inner)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    union += ran
                    inventories.add(inventory)
            with self.subTest(args=args, count=count):
                self.assertEqual(sorted(union), expected)
                self.assertEqual(len(inventories), 1)

    def test_a_filter_that_names_a_test_stays_in_its_own_partition(self):
        self.assert_partitions_run(TWOS, "a::two")
        self.assert_partitions_run(TWOS[1:], "a::two_more")

    def test_overlapping_filters_run_each_test_once(self):
        self.assert_partitions_run(TWOS, "a::two", "two_more", "a::two_more_still")
        self.assert_partitions_run(["a::one", *TWOS], "a::one", "two")

    def test_an_exact_filter_keeps_its_meaning(self):
        self.assert_partitions_run(["a::two"], "a::two", "--exact")
        self.assert_partitions_run(["a::one", "a::two"], "--exact", "a::one", "a::two")

    def test_option_arguments_are_not_filters(self):
        self.assert_partitions_run(["a::one", "a::two"], "a::", "--skip", "a::two_more")
        self.assert_partitions_run(["a::one", "a::two"], "--skip=a::two_more", "a::")
        self.assert_partitions_run(["a::two", "a::two_more_still"], "a::two", "--exact", "--skip", "a::two_more",
                                   "a::two_more", "a::two_more_still")
        self.assert_partitions_run(TWOS, "--test-threads", "1", "--color", "never", "--format", "pretty", "a::two",
                                   "-Z", "unstable-options", "--shuffle-seed", "7")

    def test_filters_after_a_separator(self):
        self.assert_partitions_run(TWOS, "--test-threads=1", "--", "a::two")

    def test_a_filter_after_a_separator_is_never_a_mode(self):
        self.assert_partitions_run(TWOS, "--", "--exact", "a::two")
        self.assert_partitions_run(TWOS, "--", "--ignored", "a::two")
        self.assert_partitions_run([], "--", "--ignored")
        self.assert_partitions_run(["db::slow_not_ignored"], "--", "--ignored", "db::slow")
        self.assert_partitions_run(["db::slow_not_ignored"], "--", "--include-ignored", "db::slow")
        self.assert_partitions_run(TWOS, "--", "--skip", "a::two")
        self.assert_partitions_run(["db::slow", "db::slower"], "--ignored", "--", "db::slow", "--exact")

    def test_an_option_value_is_never_a_mode(self):
        self.assert_partitions_run(TWOS, "--skip", "--exact", "a::two")
        self.assert_partitions_run(["a::two"], "--exact", "--skip", "--exact", "a::two")
        self.assert_partitions_run(["db::slow_not_ignored"], "--skip", "--ignored", "db::slow")
        self.assert_partitions_run(["db::slow_not_ignored"], "--skip", "--include-ignored", "db::slow")
        self.assert_partitions_run(TWOS, "--skip", "--", "a::two")

    def test_only_a_real_ignored_flag_reserves_the_moderation_binary(self):
        reserved = self.folder / "build/two-bot-core/0123456789abcdef/out/member_moderation_db-0123456789abcdef"
        reserved.parent.mkdir(parents=True)
        shutil.copy(self.folder / "fixture", reserved)
        for partition in ("", "0/1"):
            for args, expected in ((["--ignored"], []), (["--skip", "--ignored", "db::slow"], ["db::slow_not_ignored"]),
                                   (["--", "--ignored", "db::slow"], ["db::slow_not_ignored"])):
                with self.subTest(partition=partition, args=args):
                    result, ran, _ = self.run_binary(partition, *args, binary=reserved,
                                                     TWO_COV_SKIP_MEMBER_MODERATION_DB="1")
                    self.assertEqual((result.returncode, ran), (0, expected), result.stderr)

    def test_ignored_tests(self):
        self.assert_partitions_run(["db::slow_not_ignored"], "db::slow")
        self.assert_partitions_run(["db::slow", "db::slower"], "db::slow", "--ignored")
        self.assert_partitions_run(["db::slow", "db::slow_not_ignored", "db::slower"], "db::slow", "--include-ignored")

    def test_a_command_without_filters(self):
        self.assert_partitions_run(["a::one", "db::slow_not_ignored"], "--skip", "two")

    def test_an_inner_runner_keeps_its_own_arguments(self):
        self.assert_partitions_run(TWOS, "a::two", inner="env -u UNUSED_NAME")

    def test_a_command_that_selects_other_tests_fails_before_it_runs(self):
        widen = self.folder / "widen"
        widen.write_text('#!/bin/sh\nexec "$@" a::two\n')
        widen.chmod(0o755)
        result, ran, inventory = self.run_binary("1/2", "a::two", inner=str(widen))
        self.assertEqual((result.returncode, ran, inventory), (1, [], ""))
        self.assertIn("exact filters select a different set", result.stderr)


if __name__ == "__main__":
    unittest.main()
