"""Offline regressions for the affected-package pre-push command."""

import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

SCRIPTS = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("check_affected_rust", SCRIPTS / "check_affected_rust.py")
check = importlib.util.module_from_spec(SPEC)
with mock.patch.object(sys, "path", [str(SCRIPTS), *sys.path]):
    SPEC.loader.exec_module(check)

class AffectedRustTests(unittest.TestCase):

    def test_plan_propagates_normal_and_build_edges_then_dev_users(self):
        root = Path("/fixture")

        def dependency(name, kind=None):
            return {"path": str(root / "crates" / name), "kind": kind}

        def package(name, dependencies):
            return {"id": name, "name": name, "dependencies": dependencies,
                    "manifest_path": str(root / "crates" / name / "Cargo.toml")}

        packages = [package("input", []), package("middle", [dependency("input", "build")]),
                    package("library", [dependency("middle")]),
                    package("test-user", [dependency("library", "dev")]),
                    package("unaffected", [dependency("test-user")])]
        metadata = {"packages": packages, "workspace_members": [p["id"] for p in packages]}
        selected, unowned, size = check.select_packages(
            root, ["crates/input/build.rs", "docs/cutover-migration-ledger.md", "docs/build-cache.md"], metadata)
        self.assertEqual(selected, ["input", "library", "middle", "test-user"])
        self.assertEqual(unowned, ["docs/cutover-migration-ledger.md"])
        self.assertEqual(size, 5)
