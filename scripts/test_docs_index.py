"""Offline navigation, orphan and byte-budget regressions; synthetic fixtures only."""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from check_docs_index import DOC_LIMIT, INDEX_LIMIT, LARGE_DOCS, ROOT, check, dedupe, dedupe_text


class IndexFixtureTests(unittest.TestCase):
    def setUp(self):
        scratch = os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR") or os.environ.get("PAPERCLIP_SCRATCH_DIR")
        self.temp = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "docs/nested").mkdir(parents=True)
        self.index = self.root / "docs/README.md"
        self.index.write_text("# Docs\n\n## Area\n- [Navigation](README.md)\n- [Fixture](nested/one.md)\n")
        self.doc = self.root / "docs/nested/one.md"
        self.doc.write_text("# Fixture\n")

class DedupeTextTests(unittest.TestCase):

    def test_dedupe_is_idempotent(self):
        text = "# Docs\n\n\n## Area\n- [One](one.md)\n## Area\n- [One](one.md)"
        self.assertEqual(dedupe_text(dedupe_text(text)), dedupe_text(text))

class DedupeFixtureTests(unittest.TestCase):
    def setUp(self):
        scratch = os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR") or os.environ.get("PAPERCLIP_SCRATCH_DIR")
        self.temp = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "docs").mkdir(parents=True)
        self.index = self.root / "docs/README.md"
        (self.root / "docs/one.md").write_text("# One\n")
        (self.root / "docs/two.md").write_text("# Two\n")

    def cli(self, *extra):
        command = [sys.executable, str(ROOT / "scripts/check_docs_index.py"),
                   "--root", str(self.root), *extra]
        return subprocess.run(command, capture_output=True, text=True)

if __name__ == "__main__":
    unittest.main()
