#!/usr/bin/env python3
"""Offline Git fixtures for the parity ancestry and link guard."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from check_parity_baseline import BEGIN, END, ParityError, check

class ParityBaselineTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.getenv("PAPERCLIP_RUN_SCRATCH_DIR"))
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "legacy"
        self.repo.mkdir()
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        (self.repo / "src").mkdir()
        source = self.repo / "src/example.ts"
        source.write_text("root\n")
        self.git("add", ".")
        self.git("commit", "-qm", "root")
        root = self.git("rev-parse", "HEAD")
        self.git("checkout", "-qb", "old")
        source.write_text("frozen\n")
        self.git("commit", "-qam", "old freeze")
        self.old = self.git("rev-parse", "HEAD")
        self.git("checkout", "-q", "main")
        self.assertEqual(self.git("rev-parse", "HEAD"), root)
        source.write_text("frozen\n")
        self.git("commit", "-qam", "rewritten freeze")
        self.snapshot = self.git("rev-parse", "HEAD")
        source.write_text("frozen\nfix\n")
        self.git("commit", "-qam", "post-freeze fix")
        self.baseline = self.git("rev-parse", "HEAD")
        self.config = {"version": 1, "repository": "TogetherWeOwn/two-bot",
                       "historyStart": self.old, "registrySnapshot": self.snapshot,
                       "baseline": self.baseline}
        (self.root / "docs").mkdir()
        (self.root / "crates/core/tests/fixtures").mkdir(parents=True)
        self.fixture = self.root / "crates/core/tests/fixtures/legacy_registry.json"
        self.fixture.write_text(json.dumps({"revision": self.snapshot}))
        self.rows = [self.row(self.snapshot), self.row(self.baseline)]
        self.links = [f"https://github.com/TogetherWeOwn/two-bot/tree/{self.baseline}",
                      f"https://github.com/TogetherWeOwn/two-bot/blob/{self.baseline}/src/example.ts#L1-L2"]
        self.save()

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-C", str(self.repo), *args], text=True, stderr=subprocess.PIPE
        ).strip()

    def row(self, sha, status="carded", disposition="[TOG-1](/TOG/issues/TOG-1) — fixture"):
        return f"| [{sha[:7]}](https://github.com/TogetherWeOwn/two-bot/commit/{sha}) | `src/` | fixture | {status} | {disposition} |"

    def save(self):
        (self.root / "docs/parity-baseline.json").write_text(json.dumps(self.config))
        text = "\n".join(f"[source]({url})" for url in self.links)
        (self.root / "docs/parity.md").write_text(
            text + "\n" + BEGIN + "\n" + "\n".join(self.rows) + "\n" + END + "\n"
        )

    def fails(self, message):
        self.save()
        with self.assertRaisesRegex(ParityError, message):
            check(self.root, self.repo)

    def test_orphaned_baseline_fails(self):
        self.git("update-ref", "refs/heads/main", self.snapshot)
        self.fails("merge-base")

if __name__ == "__main__":
    unittest.main()
