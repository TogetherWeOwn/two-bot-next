#!/usr/bin/env python3

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

SCRIPT_DIR = Path(__file__).resolve().parent
ROOT = SCRIPT_DIR.parent
sys.path.insert(0, str(SCRIPT_DIR))
import check_migration_rollback_safe as rollback_safe  # noqa: E402
import lint_migrations as linter  # noqa: E402


PLANTED_SQUAWK_CASES = {
    "adding-required-field": "ALTER TABLE tickets ADD COLUMN required_tag TEXT NOT NULL;\n",
    "adding-not-nullable-field": "ALTER TABLE tickets ALTER COLUMN channel_id SET NOT NULL;\n",
    "adding-foreign-key-constraint": (
        "ALTER TABLE tickets ADD CONSTRAINT fk_tickets_member "
        "FOREIGN KEY (guild_id) REFERENCES members (guild_id);\n"
    ),
    "adding-serial-primary-key-field": "ALTER TABLE tickets ADD COLUMN seq SERIAL PRIMARY KEY;\n",
    "ban-concurrent-index-creation-in-transaction": (
        "BEGIN;\nCREATE INDEX CONCURRENTLY idx_tickets_status ON tickets (status);\nCOMMIT;\n"
    ),
    "ban-drop-database": "DROP DATABASE two_bot;\n",
    "ban-truncate-cascade": "TRUNCATE TABLE tickets CASCADE;\n",
    "ban-uncommitted-transaction": "BEGIN;\nCREATE TABLE temp_box (id BIGINT PRIMARY KEY);\n",
    "changing-column-type": "ALTER TABLE tickets ALTER COLUMN status TYPE INT USING status::INT;\n",
    "constraint-missing-not-valid": (
        "ALTER TABLE tickets ADD CONSTRAINT chk_status CHECK (status <> '');\n"
    ),
    "require-concurrent-index-deletion": "DROP INDEX idx_tickets_old;\n",
    "require-concurrent-reindex": "REINDEX TABLE tickets;\n",
    "transaction-nesting": "BEGIN;\nCREATE TABLE nested_box (id BIGINT PRIMARY KEY);\nCOMMIT;\n",
    "unused-ignore": (
        "-- squawk-ignore nonexistent-rule-name\n"
        "CREATE TABLE clean_box (id BIGINT PRIMARY KEY);\n"
    ),
}


def run(*args, cwd, check=True, env=None):
    return subprocess.run(
        args,
        cwd=cwd,
        check=check,
        capture_output=True,
        text=True,
        env=env,
    )


def sha256(data):
    return hashlib.sha256(data).hexdigest()


class PlantedRulesTests(unittest.TestCase):
    def test_every_kept_squawk_rule_refuses_its_planted_case_under_five_seconds(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shutil.copy2(ROOT / ".squawk.toml", root / ".squawk.toml")
            mig_dir = root / "crates/cutover/migrations"
            mig_dir.mkdir(parents=True)
            for rule, sql in PLANTED_SQUAWK_CASES.items():
                with self.subTest(rule=rule):
                    rel = "crates/cutover/migrations/0999_planted.sql"
                    (root / rel).write_text(sql, encoding="utf-8")
                    start = time.monotonic()
                    problems = linter.run_squawk([rel], root)
                    elapsed = time.monotonic() - start
                    self.assertLess(elapsed, 5.0, f"{rule} took {elapsed:.2f}s")
                    self.assertTrue(
                        any(f"[{rule}]" in p for p in problems),
                        f"expected [{rule}] in {problems}",
                    )

    def test_large_table_index_without_concurrently_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            mig_dir = root / "crates/cutover/migrations"
            mig_dir.mkdir(parents=True)
            (mig_dir / "0427_event_store.sql").write_text(
                "CREATE TABLE event_store (id BIGINT PRIMARY KEY, event_type TEXT);\n",
                encoding="utf-8",
            )

            bad = "crates/cutover/migrations/0900_bad_index.sql"
            (root / bad).write_text(
                "CREATE INDEX idx_event_store_type ON event_store (event_type);\n",
                encoding="utf-8",
            )
            problems = linter.check_large_table_indexes([bad], root)
            self.assertEqual(len(problems), 1, problems)
            self.assertIn("[large-table-index-not-concurrent]", problems[0])
            self.assertIn("'event_store'", problems[0])

            sneaky = "crates/cutover/migrations/0901_sneaky_if_not_exists.sql"
            (root / sneaky).write_text(
                "CREATE TABLE IF NOT EXISTS event_store (id BIGINT PRIMARY KEY);\n"
                "CREATE INDEX IF NOT EXISTS idx_es_sneaky ON public.event_store (id);\n",
                encoding="utf-8",
            )
            self.assertEqual(len(linter.check_large_table_indexes([sneaky], root)), 1)

            good_concurrent = "crates/cutover/migrations/0902_good_concurrent.sql"
            (root / good_concurrent).write_text(
                "-- no-transaction\n"
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_es_ok ON event_store (event_type);\n",
                encoding="utf-8",
            )
            shutil.copy2(ROOT / ".squawk.toml", root / ".squawk.toml")
            self.assertEqual(linter.check_large_table_indexes([good_concurrent], root), [])
            self.assertEqual(linter.run_squawk([good_concurrent], root), [])

            missing_no_tx = "crates/cutover/migrations/0904_missing_no_tx.sql"
            (root / missing_no_tx).write_text(
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_es_notx ON event_store (event_type);\n",
                encoding="utf-8",
            )
            no_tx_problems = linter.check_large_table_indexes([missing_no_tx], root)
            self.assertEqual(len(no_tx_problems), 1, no_tx_problems)
            self.assertIn("[ban-concurrent-index-creation-in-transaction]", no_tx_problems[0])

            # sqlx only accepts exact byte-0 lowercase `-- no-transaction`.
            for variant in (
                "-- header\n-- no-transaction\nCREATE INDEX CONCURRENTLY idx_a ON event_store (event_type);\n",
                "  -- no-transaction\nCREATE INDEX CONCURRENTLY idx_a ON event_store (event_type);\n",
                "-- NO-TRANSACTION\nCREATE INDEX CONCURRENTLY idx_a ON event_store (event_type);\n",
                "--  no-transaction\nCREATE INDEX CONCURRENTLY idx_a ON event_store (event_type);\n",
            ):
                bad_dir = "crates/cutover/migrations/0905_bad_directive.sql"
                (root / bad_dir).write_text(variant, encoding="utf-8")
                self.assertEqual(len(linter.check_large_table_indexes([bad_dir], root)), 1, variant)

            # Multi-statement `-- no-transaction` with lock_timeout + CONCURRENTLY must pass squawk.
            good_multi = "crates/cutover/migrations/0906_multi_notx.sql"
            (root / good_multi).write_text(
                "-- no-transaction\n"
                "SET lock_timeout = '5s';\n"
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_es_multi ON event_store (event_type);\n",
                encoding="utf-8",
            )
            self.assertEqual(linter.check_large_table_indexes([good_multi], root), [])
            self.assertEqual(linter.run_squawk([good_multi], root), [])

            # Double-quoted table identifiers must not bypass large-table detection.
            for quoted in (
                'CREATE INDEX idx_q1 ON "event_store" (event_type);\n',
                'CREATE INDEX idx_q2 ON public."event_store" (event_type);\n',
            ):
                qfile = "crates/cutover/migrations/0907_quoted.sql"
                (root / qfile).write_text(quoted, encoding="utf-8")
                q_problems = linter.check_large_table_indexes([qfile], root)
                self.assertEqual(len(q_problems), 1, quoted)
                self.assertIn("[large-table-index-not-concurrent]", q_problems[0])

            # Unnamed index and UNIQUE/UNLOGGED DDL extraction in contract SQL.
            extracted = linter.extract_ddl_objects(
                "CREATE UNLOGGED TABLE scratch_box (id BIGINT);\n"
                "CREATE UNIQUE INDEX idx_scratch ON scratch_box (id);\n"
                "CREATE INDEX ON scratch_box (id);\n"
            )
            self.assertIn(("table", "scratch_box"), extracted)
            self.assertIn(("index", "idx_scratch"), extracted)
            self.assertNotIn(("index", "on"), extracted)

            good_new_table = "crates/cutover/migrations/0903_new_table_idx.sql"
            (root / good_new_table).write_text(
                "CREATE TABLE fresh_small_queue (id BIGINT PRIMARY KEY, due_at TIMESTAMPTZ);\n"
                "CREATE INDEX idx_fresh_due ON fresh_small_queue (due_at);\n",
                encoding="utf-8",
            )
            self.assertEqual(linter.check_large_table_indexes([good_new_table], root), [])
            self.assertEqual(linter.run_squawk([good_new_table], root), [])

    def test_last_20_good_migrations_pass_all_rules(self):
        lock = json.loads((ROOT / "migrations.lock").read_text(encoding="utf-8"))

        def mig_num(path):
            return int(re.search(r"/([0-9]{4})_", path).group(1))

        last_20 = sorted(lock["migrations"].keys(), key=mig_num)[-20:]
        self.assertEqual(len(last_20), 20)
        start = time.monotonic()
        squawk_problems = linter.run_squawk(last_20, ROOT)
        index_problems = linter.check_large_table_indexes(last_20, ROOT)
        rollback_problems = []
        for rel in last_20:
            sql = (ROOT / rel).read_text(encoding="utf-8")
            if rollback_safe.findings(sql):
                rollback_problems.append((rel, rollback_safe.findings(sql)))
        elapsed = time.monotonic() - start
        self.assertLess(elapsed, 5.0, f"last 20 took {elapsed:.2f}s")
        self.assertEqual(squawk_problems, [], f"squawk failures on last 20: {squawk_problems}")
        self.assertEqual(index_problems, [], f"index failures on last 20: {index_problems}")
        self.assertEqual(rollback_problems, [], f"rollback failures on last 20: {rollback_problems}")


class StagedCommitTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        run("git", "init", "-q", "-b", "main", cwd=self.root)
        run("git", "config", "user.email", "ci@example.invalid", cwd=self.root)
        run("git", "config", "user.name", "CI", cwd=self.root)
        run("git", "config", "commit.gpgsign", "false", cwd=self.root)

        shutil.copy2(ROOT / ".squawk.toml", self.root / ".squawk.toml")
        (self.root / "scripts").mkdir()
        for name in (
            "check-migrations.py",
            "lint_migrations.py",
            "check_migration_rollback_safe.py",
            "script_intake.py",
        ):
            shutil.copy2(ROOT / "scripts" / name, self.root / "scripts" / name)
        shutil.copy2(ROOT / "Makefile", self.root / "Makefile")

        (self.root / "crates/cutover/migrations").mkdir(parents=True)
        (self.root / "crates/bot/src").mkdir(parents=True)
        (self.root / "sql").mkdir()
        (self.root / "crates/store/sql").mkdir(parents=True)

        # Seed a legacy bad migration in HEAD so we prove only new/changed files are checked.
        legacy_sql = (
            "CREATE TABLE event_store (id BIGINT PRIMARY KEY, event_type TEXT);\n"
            "ALTER TABLE event_store ALTER COLUMN event_type SET NOT NULL;\n"
        )
        m1 = "crates/cutover/migrations/0001_legacy.sql"
        (self.root / m1).write_text(legacy_sql, encoding="utf-8")
        self.lock_entries = {
            m1: {"sha256": sha256(legacy_sql.encode()), "justification": "Historical baseline."}
        }
        self._write_lock()

        (self.root / "crates/bot/src/lib.rs").write_text(
            'const Q: &str = "SELECT rank_key FROM web_v1.rank_counts";\n'
            'const C: &str = "SELECT live_col FROM members";\n',
            encoding="utf-8",
        )
        web_sql = (
            "-- web_v1 views\n"
            "CREATE OR REPLACE VIEW web_v1.rank_counts AS SELECT 1 AS rank_key;\n"
            "CREATE OR REPLACE VIEW web_v1.rank_ladder AS SELECT 1 AS rank_key;\n"
            "CREATE OR REPLACE VIEW web_v1.members AS SELECT 1 AS member_id;\n"
        )
        (self.root / "sql/web_v1.sql").write_text(web_sql, encoding="utf-8")
        (self.root / "crates/store/sql/web_v1.sql").write_text(web_sql, encoding="utf-8")

        run("git", "add", "-A", cwd=self.root)
        run("git", "commit", "-q", "--no-verify", "-m", "baseline", cwd=self.root)

        # Install a pre-commit hook matching the host/Makefile staged-migrations gate.
        hooks = self.root / ".githooks"
        hooks.mkdir()
        hook = hooks / "pre-commit"
        hook.write_text(
            "#!/usr/bin/env bash\nset -euo pipefail\nexec make --no-print-directory staged-migrations\n",
            encoding="utf-8",
        )
        os.chmod(hook, 0o755)
        run("git", "config", "core.hooksPath", ".githooks", cwd=self.root)

    def _write_lock(self):
        (self.root / "migrations.lock").write_text(
            json.dumps({"version": 1, "migrations": self.lock_entries}, indent=2) + "\n",
            encoding="utf-8",
        )

    def _add_migration(self, rel, sql, *, stage=True):
        (self.root / rel).write_text(sql, encoding="utf-8")
        self.lock_entries[rel] = {
            "sha256": sha256(sql.encode()),
            "justification": "Test migration.",
        }
        self._write_lock()
        if stage:
            run("git", "add", rel, "migrations.lock", cwd=self.root)

    def _commit(self, msg="test"):
        start = time.monotonic()
        res = run("git", "commit", "-m", msg, cwd=self.root, check=False)
        return res, time.monotonic() - start

    def test_3581_web_v1_change_without_migration_refused_and_with_migration_accepted(self):
        edited = (
            "-- web_v1 views\n"
            "CREATE OR REPLACE VIEW web_v1.rank_counts AS SELECT 2 AS rank_key;\n"
            "CREATE OR REPLACE VIEW web_v1.rank_ladder AS SELECT 2 AS rank_key;\n"
            "CREATE OR REPLACE VIEW web_v1.members AS SELECT 2 AS member_id;\n"
        )
        (self.root / "sql/web_v1.sql").write_text(edited, encoding="utf-8")
        (self.root / "crates/store/sql/web_v1.sql").write_text(edited, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", "crates/store/sql/web_v1.sql", cwd=self.root)

        res, elapsed = self._commit("3581 mistake")
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertLess(elapsed, 5.0)
        self.assertIn("[unapplied-sql-file]", res.stderr)
        for view in ("members", "rank_counts", "rank_ladder"):
            self.assertIn(view, res.stderr)

        # Partial migration missing `members` must still fail.
        self._add_migration(
            "crates/cutover/migrations/0002_partial_views.sql",
            "DO $$ BEGIN EXECUTE 'CREATE OR REPLACE VIEW web_v1.rank_counts AS SELECT 2'; "
            "EXECUTE 'CREATE OR REPLACE VIEW web_v1.rank_ladder AS SELECT 2'; END $$;\n",
        )
        res_partial, _ = self._commit("partial 3581 fix")
        self.assertNotEqual(res_partial.returncode, 0, res_partial.stdout + res_partial.stderr)
        self.assertIn("members", res_partial.stderr)

        # Full 0515-style migration applying all three views passes.
        self._add_migration(
            "crates/cutover/migrations/0002_partial_views.sql",
            "DO $$ BEGIN "
            "EXECUTE 'CREATE OR REPLACE VIEW web_v1.rank_counts AS SELECT 2'; "
            "EXECUTE 'CREATE OR REPLACE VIEW web_v1.rank_ladder AS SELECT 2'; "
            "EXECUTE 'CREATE OR REPLACE VIEW web_v1.members AS SELECT 2'; "
            "END $$;\n",
        )
        res_ok, elapsed_ok = self._commit("full 3581 fix")
        self.assertEqual(res_ok.returncode, 0, res_ok.stdout + res_ok.stderr)
        self.assertLess(elapsed_ok, 5.0)

    def test_comment_only_edit_to_web_v1_passes(self):
        original = (self.root / "sql/web_v1.sql").read_text(encoding="utf-8")
        (self.root / "sql/web_v1.sql").write_text("-- extra note\n" + original, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", cwd=self.root)
        res, elapsed = self._commit("comment only")
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertLess(elapsed, 5.0)

    def test_commit_checks_only_staged_new_or_changed_migrations(self):
        # Unstaged bad migration must not block an unrelated staged commit,
        # and the historical bad 0001_legacy.sql in HEAD must not block either.
        (self.root / "crates/cutover/migrations/0009_unstaged_bad.sql").write_text(
            "DROP DATABASE two_bot;\n", encoding="utf-8"
        )
        (self.root / "crates/bot/src/note.txt").write_text("hello\n", encoding="utf-8")
        run("git", "add", "crates/bot/src/note.txt", cwd=self.root)
        res, elapsed = self._commit("unrelated edit")
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertLess(elapsed, 5.0)
        (self.root / "crates/cutover/migrations/0009_unstaged_bad.sql").unlink()

        # Staged large-table non-CONCURRENT index is refused at commit.
        self._add_migration(
            "crates/cutover/migrations/0002_lock_table.sql",
            "CREATE INDEX idx_es_lock ON event_store (event_type);\n",
        )
        res_idx, elapsed_idx = self._commit("blocking index")
        self.assertNotEqual(res_idx.returncode, 0)
        self.assertIn("[large-table-index-not-concurrent]", res_idx.stderr)
        self.assertLess(elapsed_idx, 5.0)

        # Staged migration dropping a view the live release reads is refused at commit.
        self._add_migration(
            "crates/cutover/migrations/0002_lock_table.sql",
            "DROP VIEW IF EXISTS web_v1.rank_counts;\n",
        )
        res_view, elapsed_view = self._commit("drop live view")
        self.assertNotEqual(res_view.returncode, 0)
        self.assertIn("[production-read-incompatible]", res_view.stderr)
        self.assertIn("rank_counts", res_view.stderr)
        self.assertLess(elapsed_view, 5.0)


if __name__ == "__main__":
    unittest.main()
