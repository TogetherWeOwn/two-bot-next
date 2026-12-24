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

    def test_large_table_index_and_sqlx_no_tx_and_volatile_default_rules(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shutil.copy2(ROOT / ".squawk.toml", root / ".squawk.toml")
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

            # Single-statement `-- no-transaction` CONCURRENTLY passes.
            good_concurrent = "crates/cutover/migrations/0902_good_concurrent.sql"
            (root / good_concurrent).write_text(
                "-- no-transaction\n"
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_es_ok ON event_store (event_type);\n",
                encoding="utf-8",
            )
            self.assertEqual(linter.check_large_table_indexes([good_concurrent], root), [])
            self.assertEqual(linter.run_squawk([good_concurrent], root), [])

            # Multi-statement `-- no-transaction` CONCURRENTLY must be refused (sqlx simple query implicit tx).
            bad_multi = "crates/cutover/migrations/0906_multi_notx.sql"
            (root / bad_multi).write_text(
                "-- no-transaction\n"
                "SET lock_timeout = '5s';\n"
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_es_multi ON event_store (event_type);\n",
                encoding="utf-8",
            )
            multi_problems = linter.check_large_table_indexes([bad_multi], root)
            self.assertEqual(len(multi_problems), 1, multi_problems)
            self.assertIn("[ban-concurrent-index-creation-in-transaction]", multi_problems[0])
            self.assertIn("single SQL statement", multi_problems[0])

            # sqlx only accepts exact byte-0 lowercase `-- no-transaction`.
            for variant in (
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_es_notx ON event_store (event_type);\n",
                "-- header\n-- no-transaction\nCREATE INDEX CONCURRENTLY idx_a ON event_store (event_type);\n",
                "  -- no-transaction\nCREATE INDEX CONCURRENTLY idx_a ON event_store (event_type);\n",
                "-- NO-TRANSACTION\nCREATE INDEX CONCURRENTLY idx_a ON event_store (event_type);\n",
                "--  no-transaction\nCREATE INDEX CONCURRENTLY idx_a ON event_store (event_type);\n",
            ):
                bad_dir = "crates/cutover/migrations/0905_bad_directive.sql"
                (root / bad_dir).write_text(variant, encoding="utf-8")
                self.assertEqual(len(linter.check_large_table_indexes([bad_dir], root)), 1, variant)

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

            # Volatile default / GENERATED STORED on existing large table is refused; small table & constant default pass.
            bad_vol = "crates/cutover/migrations/0908_volatile_large.sql"
            (root / bad_vol).write_text(
                "ALTER TABLE event_store ADD COLUMN trace_id UUID NOT NULL DEFAULT gen_random_uuid();\n",
                encoding="utf-8",
            )
            vol_problems = linter.check_large_table_indexes([bad_vol], root)
            self.assertEqual(len(vol_problems), 1, vol_problems)
            self.assertIn("[large-table-volatile-default]", vol_problems[0])

            bad_gen = "crates/cutover/migrations/0909_stored_gen.sql"
            (root / bad_gen).write_text(
                "ALTER TABLE event_store ADD COLUMN type_len INT GENERATED ALWAYS AS (length(event_type)) STORED;\n",
                encoding="utf-8",
            )
            gen_problems = linter.check_large_table_indexes([bad_gen], root)
            self.assertEqual(len(gen_problems), 1, gen_problems)
            self.assertIn("[large-table-volatile-default]", gen_problems[0])

            bad_v7 = "crates/cutover/migrations/0911_uuidv7_identity.sql"
            (root / bad_v7).write_text(
                "ALTER TABLE event_store ADD COLUMN id_v7 UUID NOT NULL DEFAULT uuidv7();\n"
                "ALTER TABLE event_store ADD COLUMN seq_id BIGINT GENERATED ALWAYS AS IDENTITY;\n",
                encoding="utf-8",
            )
            v7_problems = linter.check_large_table_indexes([bad_v7], root)
            self.assertEqual(len(v7_problems), 2, v7_problems)
            self.assertTrue(all("[large-table-volatile-default]" in p for p in v7_problems))

            # Nested volatile calls after commas must also be caught, while string literals pass.
            bad_nested = "crates/cutover/migrations/0912_nested_volatile.sql"
            (root / bad_nested).write_text(
                "ALTER TABLE event_store ADD COLUMN trace_key TEXT NOT NULL DEFAULT concat('evt_', gen_random_uuid());\n"
                "ALTER TABLE event_store ADD COLUMN rand_key TEXT DEFAULT coalesce(null, concat('a', ',', random()::text));\n",
                encoding="utf-8",
            )
            nested_problems = linter.check_large_table_indexes([bad_nested], root)
            self.assertEqual(len(nested_problems), 2, nested_problems)
            self.assertTrue(all("[large-table-volatile-default]" in p for p in nested_problems))

            good_const = "crates/cutover/migrations/0910_const_default.sql"
            (root / good_const).write_text(
                "ALTER TABLE event_store ADD COLUMN flag BOOLEAN NOT NULL DEFAULT FALSE;\n"
                "ALTER TABLE event_store ADD COLUMN literal_txt TEXT NOT NULL DEFAULT 'gen_random_uuid()';\n"
                "ALTER TABLE event_store ADD COLUMN seen_at TIMESTAMPTZ NOT NULL DEFAULT now();\n"
                "ALTER TABLE retention_guild_purge_queue ADD COLUMN rid UUID NOT NULL DEFAULT gen_random_uuid();\n",
                encoding="utf-8",
            )
            self.assertEqual(linter.check_large_table_indexes([good_const], root), [])

            good_new_table = "crates/cutover/migrations/0903_new_table_idx.sql"
            (root / good_new_table).write_text(
                "CREATE TABLE fresh_small_queue (id BIGINT PRIMARY KEY, due_at TIMESTAMPTZ);\n"
                "CREATE INDEX idx_fresh_due ON fresh_small_queue (due_at);\n",
                encoding="utf-8",
            )
            self.assertEqual(linter.check_large_table_indexes([good_new_table], root), [])
            self.assertEqual(linter.run_squawk([good_new_table], root), [])

            # Quote-preserving normalization keeps literal whitespace distinct.
            self.assertNotEqual(
                linter.normalize_sql("SELECT 'a  b' AS label"),
                linter.normalize_sql("SELECT 'a b' AS label"),
            )
            self.assertEqual(
                linter.normalize_sql("SELECT   'a  b'   AS   label"),
                linter.normalize_sql("SELECT 'a  b' AS label"),
            )

            extracted = linter.extract_ddl_objects(
                "CREATE UNLOGGED TABLE scratch_box (id BIGINT);\n"
                "CREATE UNIQUE INDEX idx_scratch ON scratch_box (id);\n"
                "CREATE INDEX ON scratch_box (id);\n"
            )
            self.assertIn(("table", "scratch_box"), extracted)
            self.assertIn(("index", "idx_scratch"), extracted)
            self.assertNotIn(("index", "on"), extracted)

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
            "CREATE OR REPLACE FUNCTION web_v1._iso(t timestamptz) RETURNS text\n"
            "  LANGUAGE sql IMMUTABLE STRICT AS $fn$\n"
            "  SELECT to_char(t AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')\n"
            "$fn$;\n"
            "CREATE OR REPLACE VIEW web_v1.rank_counts AS SELECT 1 AS rank_key, 'a  b' AS label;\n"
            "CREATE OR REPLACE VIEW web_v1.rank_ladder AS SELECT 1 AS rank_key;\n"
            "CREATE OR REPLACE VIEW web_v1.members AS SELECT 1 AS member_id;\n"
            "CREATE OR REPLACE VIEW web_v1.next_event AS\n"
            "SELECT ue.* FROM web_v1.upcoming_events ue ORDER BY ue.starts_at LIMIT 1;\n"
            "UPDATE web_contract_meta SET contract_version = '1.3' WHERE singleton AND contract_version = '1.2';\n"
        )
        (self.root / "sql/web_v1.sql").write_text(web_sql, encoding="utf-8")
        (self.root / "crates/store/sql/web_v1.sql").write_text(web_sql, encoding="utf-8")

        run("git", "add", "-A", cwd=self.root)
        run("git", "commit", "-q", "--no-verify", "-m", "baseline", cwd=self.root)
        self.base_sha = run("git", "rev-parse", "HEAD", cwd=self.root).stdout.strip()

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

    def _ci_check(self, base_ref):
        return run(
            sys.executable,
            "scripts/check-migrations.py",
            "--base-ref",
            base_ref,
            cwd=self.root,
            check=False,
        )

    def test_3581_view_change_rejects_unrelated_table_alter_and_grant_and_accepts_view_replacement(self):
        orig = (self.root / "sql/web_v1.sql").read_text(encoding="utf-8")
        edited = orig.replace("SELECT 1 AS member_id;", "SELECT 2 AS member_id;")
        (self.root / "sql/web_v1.sql").write_text(edited, encoding="utf-8")
        (self.root / "crates/store/sql/web_v1.sql").write_text(edited, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", "crates/store/sql/web_v1.sql", cwd=self.root)

        # Negative control 1: no migration.
        res, elapsed = self._commit("3581 mistake")
        self.assertNotEqual(res.returncode, 0)
        self.assertLess(elapsed, 5.0)
        self.assertIn("[unapplied-sql-file]", res.stderr)
        self.assertIn("view web_v1.members", res.stderr)
        self.assertNotEqual(self._ci_check(self.base_sha).returncode, 0)

        # Negative control 2: migration only alters the underlying `members` table.
        self._add_migration(
            "crates/cutover/migrations/0002_unrelated_alter.sql",
            "ALTER TABLE members ADD COLUMN audit_label TEXT;\n",
        )
        res_alter, _ = self._commit("unrelated alter")
        self.assertNotEqual(res_alter.returncode, 0, res_alter.stdout + res_alter.stderr)
        self.assertIn("view web_v1.members", res_alter.stderr)
        self.assertNotEqual(self._ci_check(self.base_sha).returncode, 0)

        # Negative control 3: migration only grants on `web_v1.members`.
        self._add_migration(
            "crates/cutover/migrations/0002_unrelated_alter.sql",
            "GRANT SELECT ON web_v1.members TO two_bot_runtime;\n",
        )
        res_grant, _ = self._commit("grant only")
        self.assertNotEqual(res_grant.returncode, 0, res_grant.stdout + res_grant.stderr)
        self.assertIn("view web_v1.members", res_grant.stderr)
        self.assertNotEqual(self._ci_check(self.base_sha).returncode, 0)

        # Negative control 4: migration replaces view in wrong schema (`public.members`).
        self._add_migration(
            "crates/cutover/migrations/0002_unrelated_alter.sql",
            "CREATE OR REPLACE VIEW public.members AS SELECT 2 AS member_id;\n",
        )
        res_wrong_schema, _ = self._commit("wrong schema view")
        self.assertNotEqual(res_wrong_schema.returncode, 0)
        self.assertIn("view web_v1.members", res_wrong_schema.stderr)

        # Negative control 5: ALTER VIEW metadata alone does not replace the view definition.
        self._add_migration(
            "crates/cutover/migrations/0002_unrelated_alter.sql",
            "ALTER VIEW web_v1.members SET (security_invoker = true);\n",
        )
        res_alter_view, _ = self._commit("alter view metadata only")
        self.assertNotEqual(res_alter_view.returncode, 0)
        self.assertIn("view web_v1.members", res_alter_view.stderr)
        self.assertNotEqual(self._ci_check(self.base_sha).returncode, 0)

        # Negative control 6: stale view body (old `SELECT 1 AS member_id`) is refused.
        self._add_migration(
            "crates/cutover/migrations/0002_unrelated_alter.sql",
            "CREATE OR REPLACE VIEW web_v1.members AS SELECT 1 AS member_id;\n",
        )
        res_stale, _ = self._commit("stale members view")
        self.assertNotEqual(res_stale.returncode, 0)
        self.assertIn("view web_v1.members", res_stale.stderr)
        self.assertNotEqual(self._ci_check(self.base_sha).returncode, 0)

        # Positive control 1: matching direct CREATE OR REPLACE VIEW web_v1.members passes commit + CI.
        self._add_migration(
            "crates/cutover/migrations/0002_unrelated_alter.sql",
            "CREATE OR REPLACE VIEW web_v1.members AS SELECT 2 AS member_id;\n",
        )
        res_ok, elapsed_ok = self._commit("replace web_v1.members")
        self.assertEqual(res_ok.returncode, 0, res_ok.stdout + res_ok.stderr)
        self.assertLess(elapsed_ok, 5.0)
        self.assertEqual(self._ci_check(self.base_sha).returncode, 0)

    def test_stale_next_event_do_loop_iso_function_and_split_commit_amend_workflows(self):
        # Run on a feature branch so we also verify migration-first split commits and --amend vs CI.
        run("git", "checkout", "-q", "-b", "feat/contract-final-effect", cwd=self.root)
        orig = (self.root / "sql/web_v1.sql").read_text(encoding="utf-8")

        # 1. Exact re-review repro: web_v1.next_event adds ue.event_id to ORDER BY; stale migration refused.
        edited_ne = orig.replace(
            "ORDER BY ue.starts_at LIMIT 1;",
            "ORDER BY ue.starts_at, ue.event_id LIMIT 1;",
        )
        (self.root / "sql/web_v1.sql").write_text(edited_ne, encoding="utf-8")
        (self.root / "crates/store/sql/web_v1.sql").write_text(edited_ne, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", "crates/store/sql/web_v1.sql", cwd=self.root)
        self._add_migration(
            "crates/cutover/migrations/0002_next_event.sql",
            "CREATE OR REPLACE VIEW web_v1.next_event AS\n"
            "SELECT ue.* FROM web_v1.upcoming_events ue ORDER BY ue.starts_at LIMIT 1;\n",
        )
        res_stale_ne, _ = self._commit("stale next_event")
        self.assertNotEqual(res_stale_ne.returncode, 0)
        self.assertIn("view web_v1.next_event", res_stale_ne.stderr)
        self.assertNotEqual(self._ci_check("main").returncode, 0)

        # Matching migration passes commit + CI.
        self._add_migration(
            "crates/cutover/migrations/0002_next_event.sql",
            "CREATE OR REPLACE VIEW web_v1.next_event AS\n"
            "SELECT ue.*\nFROM web_v1.upcoming_events ue\nORDER BY ue.starts_at, ue.event_id\nLIMIT 1;\n",
        )
        res_ok_ne, _ = self._commit("matching next_event")
        self.assertEqual(res_ok_ne.returncode, 0, res_ok_ne.stdout + res_ok_ne.stderr)
        self.assertEqual(self._ci_check("main").returncode, 0)

        # 2. Later edit to sql/web_v1.sql makes previously matching 0002 stale (both new commit & --amend).
        edited_ne_v3 = edited_ne.replace(
            "ORDER BY ue.starts_at, ue.event_id LIMIT 1;",
            "ORDER BY ue.starts_at DESC, ue.event_id LIMIT 1;",
        )
        (self.root / "sql/web_v1.sql").write_text(edited_ne_v3, encoding="utf-8")
        (self.root / "crates/store/sql/web_v1.sql").write_text(edited_ne_v3, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", "crates/store/sql/web_v1.sql", cwd=self.root)
        res_later_stale, _ = self._commit("later edit stale")
        self.assertNotEqual(res_later_stale.returncode, 0)
        self.assertIn("view web_v1.next_event", res_later_stale.stderr)
        self.assertNotEqual(self._ci_check("main").returncode, 0)

        res_amend_stale = run("git", "commit", "--amend", "--no-edit", cwd=self.root, check=False)
        self.assertNotEqual(res_amend_stale.returncode, 0)
        self.assertIn("view web_v1.next_event", res_amend_stale.stderr)

        # Updating 0002 to v3 and running --amend passes commit + CI.
        self._add_migration(
            "crates/cutover/migrations/0002_next_event.sql",
            "CREATE OR REPLACE VIEW web_v1.next_event AS\n"
            "SELECT ue.* FROM web_v1.upcoming_events ue ORDER BY ue.starts_at DESC, ue.event_id LIMIT 1;\n",
        )
        res_amend_ok = run("git", "commit", "--amend", "--no-edit", cwd=self.root, check=False)
        self.assertEqual(res_amend_ok.returncode, 0, res_amend_ok.stdout + res_amend_ok.stderr)
        self.assertEqual(self._ci_check("main").returncode, 0)

        # 3. Stale function body (`web_v1._iso`) and wrong return type refused; matching passes.
        edited_iso = edited_ne_v3.replace(
            "'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'",
            "'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'",
        )
        (self.root / "sql/web_v1.sql").write_text(edited_iso, encoding="utf-8")
        (self.root / "crates/store/sql/web_v1.sql").write_text(edited_iso, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", "crates/store/sql/web_v1.sql", cwd=self.root)
        self._add_migration(
            "crates/cutover/migrations/0003_iso.sql",
            "CREATE OR REPLACE FUNCTION web_v1._iso(t timestamptz) RETURNS text\n"
            "  LANGUAGE sql IMMUTABLE STRICT AS $fn$\n"
            "  SELECT to_char(t AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')\n"
            "$fn$;\n",
        )
        res_stale_iso, _ = self._commit("stale _iso")
        self.assertNotEqual(res_stale_iso.returncode, 0)
        self.assertIn("function web_v1._iso", res_stale_iso.stderr)
        self.assertNotEqual(self._ci_check("main").returncode, 0)

        # Matching _iso with different dollar-quote tag ($$) and type alias passes commit + CI.
        self._add_migration(
            "crates/cutover/migrations/0003_iso.sql",
            "CREATE OR REPLACE FUNCTION web_v1._iso(t TIMESTAMP WITH TIME ZONE) RETURNS text\n"
            "  LANGUAGE sql IMMUTABLE RETURNS NULL ON NULL INPUT AS $$\n"
            "  SELECT to_char(t AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')\n"
            "$$;\n",
        )
        res_ok_iso, _ = self._commit("matching _iso")
        self.assertEqual(res_ok_iso.returncode, 0, res_ok_iso.stdout + res_ok_iso.stderr)
        self.assertEqual(self._ci_check("main").returncode, 0)

        # 4. Migration-first split commit on feature branch: Commit A adds migration, Commit B edits contract SQL.
        self._add_migration(
            "crates/cutover/migrations/0004_rank_ladder_split.sql",
            "CREATE OR REPLACE VIEW web_v1.rank_ladder AS SELECT 9 AS rank_key;\n",
        )
        res_mig_first, _ = self._commit("migration first")
        self.assertEqual(res_mig_first.returncode, 0, res_mig_first.stdout + res_mig_first.stderr)

        # Matching contract SQL in next commit passes both commit hook and CI.
        edited_split = edited_iso.replace("SELECT 1 AS rank_key;", "SELECT 9 AS rank_key;")
        (self.root / "sql/web_v1.sql").write_text(edited_split, encoding="utf-8")
        (self.root / "crates/store/sql/web_v1.sql").write_text(edited_split, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", "crates/store/sql/web_v1.sql", cwd=self.root)
        res_sql_second, _ = self._commit("matching sql second")
        self.assertEqual(res_sql_second.returncode, 0, res_sql_second.stdout + res_sql_second.stderr)
        self.assertEqual(self._ci_check("main").returncode, 0)

        # 5. Stale DO-loop view body and literal whitespace inside DO-loop body are refused.
        edited_do = edited_split.replace("'a  b' AS label", "'a b' AS label")
        (self.root / "sql/web_v1.sql").write_text(edited_do, encoding="utf-8")
        (self.root / "crates/store/sql/web_v1.sql").write_text(edited_do, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", "crates/store/sql/web_v1.sql", cwd=self.root)
        self._add_migration(
            "crates/cutover/migrations/0005_do_loop.sql",
            "DO $migration$\n"
            "DECLARE\n"
            "  web text := CASE current_schema() WHEN 'public' THEN 'web_v1' ELSE current_schema() || '_web_v1' END;\n"
            "  view_name text; definition text;\n"
            "BEGIN\n"
            "  FOR view_name, definition IN VALUES\n"
            "    ('rank_counts', $v$SELECT 1 AS rank_key, 'a  b' AS label$v$)\n"
            "  LOOP\n"
            "    EXECUTE format('CREATE OR REPLACE VIEW %I.%I AS ', web, view_name) || definition;\n"
            "  END LOOP;\n"
            "END $migration$;\n",
        )
        res_do_ws, _ = self._commit("stale literal whitespace in DO loop")
        self.assertNotEqual(res_do_ws.returncode, 0)
        self.assertIn("view web_v1.rank_counts", res_do_ws.stderr)
        self.assertNotEqual(self._ci_check("main").returncode, 0)

        # Fixing literal whitespace inside DO loop passes commit + CI.
        self._add_migration(
            "crates/cutover/migrations/0005_do_loop.sql",
            "DO $migration$\n"
            "DECLARE\n"
            "  web text := CASE current_schema() WHEN 'public' THEN 'web_v1' ELSE current_schema() || '_web_v1' END;\n"
            "  view_name text; definition text;\n"
            "BEGIN\n"
            "  FOR view_name, definition IN VALUES\n"
            "    ('rank_counts', $v$SELECT 1 AS rank_key, 'a b' AS label$v$)\n"
            "  LOOP\n"
            "    EXECUTE format('CREATE OR REPLACE VIEW %I.%I AS ', web, view_name) || definition;\n"
            "  END LOOP;\n"
            "END $migration$;\n",
        )
        res_do_ok, _ = self._commit("matching literal whitespace in DO loop")
        self.assertEqual(res_do_ok.returncode, 0, res_do_ok.stdout + res_do_ok.stderr)
        self.assertEqual(self._ci_check("main").returncode, 0)

    def test_0515_dynamic_do_view_loop_and_literal_whitespace_and_contract_version_and_deleted_mirror(self):
        orig = (self.root / "sql/web_v1.sql").read_text(encoding="utf-8")
        # 1. Quote-preserving whitespace change in string literal ('a  b' -> 'a b') is caught.
        ws_edited = orig.replace("'a  b' AS label", "'a b' AS label")
        (self.root / "sql/web_v1.sql").write_text(ws_edited, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", cwd=self.root)
        res_ws, _ = self._commit("literal whitespace")
        self.assertNotEqual(res_ws.returncode, 0)
        self.assertIn("view web_v1.rank_counts", res_ws.stderr)

        # 2. Dynamic 0515-style DO block replacing all changed views with exact definitions passes.
        all_views_edited = (
            ws_edited
            .replace("SELECT 1 AS rank_key, 'a b' AS label", "SELECT 2 AS rank_key, 'a b' AS label")
            .replace("SELECT 1 AS rank_key;", "SELECT 2 AS rank_key;")
            .replace("SELECT 1 AS member_id;", "SELECT 2 AS member_id;")
            .replace("contract_version = '1.3'", "contract_version = '1.4'")
        )
        (self.root / "sql/web_v1.sql").write_text(all_views_edited, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", cwd=self.root)
        dynamic_views_only = (
            "DO $migration$\n"
            "DECLARE\n"
            "  web text := CASE current_schema() WHEN 'public' THEN 'web_v1' ELSE current_schema() || '_web_v1' END;\n"
            "  view_name text; definition text;\n"
            "BEGIN\n"
            "  FOR view_name, definition IN VALUES\n"
            "    ('rank_counts', $v$SELECT 2 AS rank_key, 'a b' AS label$v$),\n"
            "    ('rank_ladder', $v$SELECT 2 AS rank_key$v$),\n"
            "    ('members', $v$SELECT 2 AS member_id$v$)\n"
            "  LOOP\n"
            "    EXECUTE format('CREATE OR REPLACE VIEW %I.%I AS ', web, view_name) || definition;\n"
            "  END LOOP;\n"
            "END $migration$;\n"
        )
        self._add_migration("crates/cutover/migrations/0002_dynamic_views.sql", dynamic_views_only)
        # Missing contract_version '1.4' update must be refused!
        res_no_cv, _ = self._commit("missing contract version")
        self.assertNotEqual(res_no_cv.returncode, 0)
        self.assertIn("contract_version '1.4'", res_no_cv.stderr)
        self.assertNotEqual(self._ci_check(self.base_sha).returncode, 0)

        # Adding UPDATE web_contract_meta SET contract_version = '1.4' makes commit + CI pass!
        self._add_migration(
            "crates/cutover/migrations/0002_dynamic_views.sql",
            dynamic_views_only
            + "UPDATE web_contract_meta SET contract_version = '1.4' WHERE singleton AND contract_version = '1.3';\n",
        )
        res_dyn_ok, _ = self._commit("dynamic views plus contract version")
        self.assertEqual(res_dyn_ok.returncode, 0, res_dyn_ok.stdout + res_dyn_ok.stderr)
        self.assertEqual(self._ci_check(self.base_sha).returncode, 0)

        # 3. Deleting the store mirror crates/store/sql/web_v1.sql must be refused at commit and CI.
        base_after = run("git", "rev-parse", "HEAD", cwd=self.root).stdout.strip()
        (self.root / "crates/store/sql/web_v1.sql").unlink()
        run("git", "add", "-u", "crates/store/sql/web_v1.sql", cwd=self.root)
        res_del, _ = self._commit("delete web_v1 mirror")
        self.assertNotEqual(res_del.returncode, 0)
        self.assertIn("watched contract SQL file was deleted", res_del.stderr)
        self.assertNotEqual(self._ci_check(base_after).returncode, 0)

    def test_comment_only_edit_to_web_v1_passes(self):
        original = (self.root / "sql/web_v1.sql").read_text(encoding="utf-8")
        (self.root / "sql/web_v1.sql").write_text("-- extra note\n" + original, encoding="utf-8")
        run("git", "add", "sql/web_v1.sql", cwd=self.root)
        res, elapsed = self._commit("comment only")
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertLess(elapsed, 5.0)

    def test_commit_checks_only_staged_new_or_changed_migrations(self):
        (self.root / "crates/cutover/migrations/0009_unstaged_bad.sql").write_text(
            "DROP DATABASE two_bot;\n", encoding="utf-8"
        )
        (self.root / "crates/bot/src/note.txt").write_text("hello\n", encoding="utf-8")
        run("git", "add", "crates/bot/src/note.txt", cwd=self.root)
        res, elapsed = self._commit("unrelated edit")
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertLess(elapsed, 5.0)
        (self.root / "crates/cutover/migrations/0009_unstaged_bad.sql").unlink()

        self._add_migration(
            "crates/cutover/migrations/0002_lock_table.sql",
            "CREATE INDEX idx_es_lock ON event_store (event_type);\n",
        )
        res_idx, elapsed_idx = self._commit("blocking index")
        self.assertNotEqual(res_idx.returncode, 0)
        self.assertIn("[large-table-index-not-concurrent]", res_idx.stderr)
        self.assertLess(elapsed_idx, 5.0)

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
