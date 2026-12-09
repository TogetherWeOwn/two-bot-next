"""Reconstruct catalog candidates in disposable repositories without a database."""

import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from ci.staging_rollback_compatibility import MIGRATION_PATHS, Refused, git, git_environment
import retained_pre_catalog as catalog
from rollback_planner_inventory import CATALOGS
from script_intake import decode_json
sys.path.pop(0)

ROOT = Path(__file__).resolve().parents[2]
ORIGINAL = "d8b6c1503fd72a7533ea96979f8c2ddc794e6737"
LANDED = "28990125adbc3a636c6a70e9a99d8dbd9f77fbcd"
FENCE = f"{MIGRATION_PATHS[0]}/0475_attendance_recovery_boundary.sql"
STORE = f"{MIGRATION_PATHS[1]}/0465_pause_resume_marker.sql"
LOCK = "migrations.lock"

class RetainedPreCatalogTests(unittest.TestCase):
    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.repo = Path(scratch.name)
        self.git("init", "--object-format=sha1", "--template=")
        objects = git(ROOT, "rev-parse", "--path-format=absolute", "--git-path", "objects")
        (self.repo / ".git/objects/info/alternates").write_bytes(objects)
        self.git("restore", f"--source={ORIGINAL}", "--worktree", "--", *MIGRATION_PATHS, LOCK)
        self.original = self.commit()

        self.fence = self.repo / FENCE
        self.sql = git(ROOT, "show", f"{LANDED}:{FENCE}")
        self.fence.write_bytes(self.sql)
        self.lock = self.repo / LOCK
        original_lock = decode_json(self.lock.read_bytes())
        landed_lock = decode_json(git(ROOT, "show", f"{LANDED}:{LOCK}"))
        original_lock["migrations"][FENCE] = landed_lock["migrations"][FENCE]
        self.lock_bytes = (json.dumps(original_lock, indent=2) + "\n").encode()
        self.lock.write_bytes(self.lock_bytes)
        self.reconstruction = self.commit()

    def git(self, *args):
        return subprocess.run(
            ["git", "--no-replace-objects", "-C", self.repo, "-c", "core.hooksPath=/dev/null",
             "-c", "core.autocrlf=false", "-c", "core.fileMode=true", "-c", "core.excludesFile=/dev/null",
             "-c", "user.name=Catalog Fixture", "-c", "user.email=catalog@example.invalid", *args],
            env={**git_environment(), "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull},
            check=True, capture_output=True, timeout=10,
        ).stdout

    def commit(self):
        self.git("add", "--all")
        self.git("commit", "--no-gpg-sign", "-m", "Disposable catalog")
        return self.git("rev-parse", "HEAD").decode().strip()

    def assert_refused(self, sha, reason):
        with self.assertRaisesRegex(Refused, f"^{reason}$"):
            catalog.verify_retained_catalog(self.repo, sha)

    def test_refuses_omitted_altered_and_extra_cutover_sql(self):
        self.assert_refused(self.original, "retained_catalog_tree_mismatch")
        self.fence.write_bytes(self.sql + b"\n")
        self.assert_refused(self.commit(), "retained_catalog_tree_mismatch")
        self.fence.write_bytes(self.sql)
        self.fence.with_name("0476_extra.sql").write_text("SELECT 1;\n")
        self.assert_refused(self.commit(), "retained_catalog_tree_mismatch")

    def test_refuses_store_ledger_catalog_substitution_at_same_version(self):
        store = self.repo / STORE
        store.write_bytes(store.read_bytes() + b"\n")
        self.assert_refused(self.commit(), "retained_catalog_tree_mismatch")

if __name__ == "__main__":
    unittest.main()
