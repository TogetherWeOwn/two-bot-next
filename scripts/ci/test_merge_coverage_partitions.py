"""Offline contracts for the coverage merge's partition and inventory checks."""

import importlib.util
import os
from pathlib import Path
import tempfile
import unittest
import unittest.mock

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("merge_coverage_shards", ROOT / "scripts/ci/merge-coverage-shards.py")
merge = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(merge)
X, Y = "a" * 64, "b" * 64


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
            self.bind(index, f"bin-a\t3\t{X}\nbin-b\t1\t{Y}\n")
        self.assertEqual(len(merge.artifact_reports(Path("."), 3)), 3)
        # Shard 1 listed one binary fewer, so its partition could miss tests.
        self.bind(1, f"bin-a\t3\t{X}\n")
        with self.assertRaisesRegex(ValueError, "different test inventories"):
            merge.artifact_reports(Path("."), 3)

    def test_missing_malformed_inventory_or_edited_stamp_fails_closed(self):
        with self.assertRaises(OSError):
            self.bind(0, None)
        with self.assertRaisesRegex(ValueError, "malformed test inventory"):
            self.bind(0, "bin-a\t3\tnot-a-digest\n")
        # Rows fill the cap exactly; the newline after them is byte cap + 1, and
        # another binary follows. The overflow must fail, not be split away.
        row = f"bin-a\t3\t{X}\n"
        rows = row * (merge.IDENTITY_CAP // len(row) - 1)
        last = f"bin-{'x' * (merge.IDENTITY_CAP - len(rows) - (len(row) - 2))}\t3\t{X}"
        with self.assertRaisesRegex(ValueError, "oversized"):
            self.bind(0, rows + last + f"\nbin-z\t1\t{Y}\n")
        Path("lcov-shard-0.info").unlink()
        self.bind(1, f"bin-a\t3\t{X}\n")
        stamp, self.shards = Path("lcov-shard-1.identity"), {1: self.shards[1]}
        bound = stamp.read_text()
        for edited in (bound.replace('{"sweep-ignored"', '{"sweep-other"'),
                       bound + " " * merge.IDENTITY_CAP):  # renamed leg; padding past the cap
            stamp.write_text(edited)
            with self.subTest(size=len(edited)), self.assertRaisesRegex(ValueError, "identity mismatch"):
                merge.artifact_reports(Path("."), 1)


if __name__ == "__main__":
    unittest.main()
