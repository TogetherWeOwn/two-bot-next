"""Offline evidence for the exact predecessor source and both stamp inputs."""

import hashlib
from io import BytesIO
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / "scripts/predecessor_build_source.py"
BASE = "d314f4c63ecbea263aa953bc8a649a444a97da7c"
sys.path.insert(0, str(TOOL.parent))
from predecessor_build_source import verify_archive

class PredecessorBuildSourceTests(unittest.TestCase):
    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=ROOT, timeout=30)

    def export(self, revision, destination, *, env=None):
        return subprocess.run([sys.executable, TOOL, "--source", revision, destination],
                              capture_output=True, text=True, timeout=30, env=env)

    def test_refuses_changed_or_missing_archive_inputs(self):
        tree = self.git("rev-parse", f"{BASE}^{{tree}}").decode().strip()
        original = self.git("show", f"{BASE}:Dockerfile")
        mismatch = "archive bytes or file mode differ"
        for content, mode, reason in ((original + b"\n", 0o644, mismatch),
                                      (original, 0o755, mismatch),
                                      (original, 0o644, "archive is missing files")):
            with self.subTest(mode=oct(mode), reason=reason), tempfile.TemporaryDirectory() as scratch:
                archive = Path(scratch) / "source.tar"
                with tarfile.open(archive, "w:") as output:
                    info = tarfile.TarInfo("Dockerfile")
                    info.mode = mode
                    info.size = len(content)
                    output.addfile(info, BytesIO(content))
                with self.assertRaisesRegex(ValueError, reason):
                    verify_archive(archive, tree)

if __name__ == "__main__":
    unittest.main()
