#!/usr/bin/env python3

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_migration_rollback_safe as check  # noqa: E402

MIGRATIONS = "crates/cutover/migrations"


def run(*args, cwd):
    return subprocess.run(args, cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class Findings(unittest.TestCase):
    def kinds(self, sql):
        return check.findings(sql)

    def test_drop_rename_and_not_null(self):
        self.assertEqual(self.kinds("DROP TABLE IF EXISTS old_things;"), [("drop", "old_things")])
        self.assertEqual(self.kinds("ALTER TABLE t DROP COLUMN legacy;"), [("drop", "legacy")])
        self.assertEqual(self.kinds("ALTER TABLE t RENAME COLUMN a TO b;"), [("drop", "a")])
        self.assertEqual(self.kinds("ALTER TABLE t RENAME TO u;"), [("drop", "t")])
        self.assertEqual(self.kinds("ALTER TABLE t ADD COLUMN c TEXT NOT NULL;"), [("not-null", "c")])

    def test_unkeyworded_drop_and_column_tightening(self):
        self.assertEqual(self.kinds("ALTER TABLE t DROP legacy;"), [("drop", "legacy")])
        self.assertEqual(self.kinds("ALTER TABLE t ALTER COLUMN a SET NOT NULL;"), [("drop", "a")])
        self.assertEqual(self.kinds("ALTER TABLE t ALTER COLUMN a TYPE TEXT;"), [("drop", "a")])

    def test_safe_statements(self):
        for sql in (
            "CREATE TABLE t (id BIGINT NOT NULL, name TEXT NOT NULL);",
            "ALTER TABLE t ADD COLUMN c TEXT NOT NULL DEFAULT '';",
            "ALTER TABLE t ADD COLUMN c TEXT;",
            "ALTER TABLE t ADD COLUMN id BIGSERIAL NOT NULL;",
            "ALTER TABLE t ADD CONSTRAINT k CHECK (a IS NOT NULL);",
            "-- DROP TABLE commented;\nCREATE INDEX i ON t (a);",
            "ALTER TABLE t DROP CONSTRAINT k;",
            "ALTER TABLE t ALTER COLUMN a DROP NOT NULL;",
            "ALTER TABLE t ALTER COLUMN a SET DEFAULT 1;",
        ):
            self.assertEqual(self.kinds(sql), [], sql)


class Repo(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = self.tmp.name
        run("git", "init", "-q", "-b", "main", cwd=self.dir)
        run("git", "config", "user.email", "t@example.com", cwd=self.dir)
        run("git", "config", "user.name", "t", cwd=self.dir)
        (Path(self.dir) / "crates/bot/src").mkdir(parents=True)
        (Path(self.dir) / MIGRATIONS).mkdir(parents=True)
        (Path(self.dir) / "crates/bot/src/lib.rs").write_text("fn q() { let _ = \"SELECT live_col FROM things\"; }\n")
        (Path(self.dir) / MIGRATIONS / "0001_init.sql").write_text("CREATE TABLE things (live_col TEXT, dead_col TEXT);\n")
        run("git", "add", "-A", cwd=self.dir)
        run("git", "commit", "-qm", "base", cwd=self.dir)
        self.base = run("git", "rev-parse", "HEAD", cwd=self.dir)

    def check(self, sql):
        (Path(self.dir) / MIGRATIONS / "0002_change.sql").write_text(sql)
        run("git", "add", "-A", cwd=self.dir)
        run("git", "commit", "-qm", "change", cwd=self.dir)
        cwd = os.getcwd()
        os.chdir(self.dir)
        try:
            return check.main(["--base", self.base])
        finally:
            os.chdir(cwd)

    def test_dropping_a_name_the_live_release_uses_fails(self):
        self.assertEqual(self.check("ALTER TABLE things DROP COLUMN live_col;\n"), 1)

    def test_dropping_an_unused_name_passes(self):
        self.assertEqual(self.check("ALTER TABLE things DROP COLUMN dead_col;\n"), 0)

    def test_acknowledged_name_passes(self):
        self.assertEqual(self.check("-- rollback-safe-drop: live_col\nALTER TABLE things DROP COLUMN live_col;\n"), 0)

    def test_not_null_without_default_fails(self):
        self.assertEqual(self.check("ALTER TABLE things ADD COLUMN extra TEXT NOT NULL;\n"), 1)

    def test_expand_passes(self):
        self.assertEqual(self.check("ALTER TABLE things ADD COLUMN extra TEXT NOT NULL DEFAULT 'x';\n"), 0)

    def test_missing_base_passes(self):
        self.assertEqual(check.main(["--base", ""]), 0)
        self.assertEqual(check.main(["--base", "0" * 40]), 0)

    def test_git_grep_error_fails_closed(self):
        with self.assertRaises(RuntimeError):
            check.used_in_base("not-a-valid-commit-ref", "live_col")


if __name__ == "__main__":
    unittest.main()
