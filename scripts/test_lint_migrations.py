#!/usr/bin/env python3

from collections.abc import Mapping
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
from typing import Protocol
import unittest
from unittest.mock import patch

SCRIPT_DIR = Path(__file__).resolve().parent
ROOT = SCRIPT_DIR.parent
sys.path.insert(0, str(SCRIPT_DIR))
import check_migration_rollback_safe as rollback_safe  # noqa: E402
import script_intake as intake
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


def setUpModule():
    # A cold cache downloads squawk here, so the download never counts against a test's time limit.
    linter.resolve_squawk()


class PlantedRulesTests(unittest.TestCase):
    def test_comment_text_is_not_concurrent_ddl(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rel = "crates/cutover/migrations/0001_note.sql"
            file = root / rel
            file.parent.mkdir(parents=True)
            note = "COMMENT ON TABLE events IS 'Use CREATE INDEX CONCURRENTLY';"
            file.write_text(note)
            self.assertEqual(linter.check_large_table_indexes([rel], root), [])
            file.write_text(note + " CREATE INDEX CONCURRENTLY i ON events (id);")
            self.assertTrue(linter.check_large_table_indexes([rel], root))

    def test_squawk_missing_line_names_the_finding(self) -> None:
        result = subprocess.CompletedProcess(["squawk"], 1, stdout='[{"file":"migration.sql"}]', stderr="")
        with patch.object(subprocess, "run", return_value=result):
            with self.assertRaisesRegex(linter.LintError, r"Squawk findings\[0\].*line"):
                linter._run_squawk_batch("squawk", ROOT / ".squawk.toml", ["migration.sql"], ROOT, assume_in_tx=True)

    def test_unverified_local_squawk_is_never_executed(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, RUNNER_TEMP=tmp, SQUAWK_BIN=""):
            binary = Path(tmp) / "local"
            binary.write_text("wrong checksum")
            with patch.object(shutil, "which", return_value=str(binary)), patch.object(subprocess, "run") as run:
                run.return_value.returncode = 1
                with self.assertRaises(linter.LintError):
                    linter.resolve_squawk()
                self.assertEqual([call.args[0][0] for call in run.call_args_list], ["curl"])
                os.environ["SQUAWK_BIN"] = str(binary)
                with self.assertRaises(linter.LintError):
                    linter.resolve_squawk()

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

    def test_statements_inside_do_blocks_are_checked_like_top_level_ones(self):
        check = "ALTER TABLE event_store ADD CONSTRAINT probe_c CHECK (guild_id <> '')"
        guard = "IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'probe_c') THEN {} END IF;"

        def block(body):
            return f"-- header\nDO $$\nBEGIN\n  {body}\nEND\n$$;\n"

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shutil.copy2(ROOT / ".squawk.toml", root / ".squawk.toml")
            (root / "crates/cutover/migrations").mkdir(parents=True)
            rel = "crates/cutover/migrations/0999_planted.sql"

            def problems(sql):
                (root / rel).write_text(sql, encoding="utf-8")
                return linter.run_squawk([rel], root) + linter.check_large_table_indexes([rel], root)

            for rule, sql in PLANTED_SQUAWK_CASES.items():
                if sql.startswith("BEGIN;"):
                    continue
                forms = {"static": sql, "guarded": guard.format(sql)}
                if not sql.startswith("--"):
                    statement = sql.strip().rstrip(";").replace("'", "''")
                    forms["execute"] = f"EXECUTE '{statement}';"
                for form, body in forms.items():
                    with self.subTest(rule=rule, form=form):
                        self.assertTrue(any(f"[{rule}]" in p for p in problems(block(body))))

            rule = "[constraint-missing-not-valid]"
            for name, sql, line, expected in (
                ("line of the statement", block(f"PERFORM 1;\n  -- why\n\n  {check};"), 7, rule),
                ("one-line block", f"DO $$ BEGIN {check}; END $$;\n", 1, rule),
                ("quoted body", "DO '\nBEGIN\n  " + check.replace("'", "''") + ";\nEND';\n", 3, rule),
                ("later branch", block(f"IF false THEN NULL;\n  ELSE {check}; END IF;"), 5, rule),
                ("after RETURN", block(f"RETURN;\n  {check};"), 5, rule),
                ("exception handler", block(f"NULL; EXCEPTION WHEN others THEN\n  {check};"), 5, rule),
                ("after the block", block("NULL;") + check + ";\n", 7, rule),
                (
                    "name from a query",
                    block(
                        "FOR t IN SELECT 'events' LOOP\n"
                        "    EXECUTE format('ALTER TABLE %I ALTER COLUMN x TYPE text', t);\n  END LOOP;"
                    ),
                    5,
                    "[changing-column-type]",
                ),
                ("nested block", block(f"EXECUTE $x$ DO $y$ BEGIN\n {check}; END $y$ $x$;"), 4, rule),
                ("COMMIT", block("COMMIT;"), 4, "[transaction-nesting]"),
                ("SQL in a variable", block("sql := 'DROP TABLE a';\n  EXECUTE sql;"), 5, "[unreadable-do-block]"),
                ("unknown keyword", block("EXECUTE 'AL' || x || ' TABLE a';"), 4, "[unreadable-do-block]"),
                ("other language", "DO LANGUAGE plpython3u $$ pass $$;\n", 1, "[unreadable-do-block]"),
            ):
                with self.subTest(refused=name):
                    found = problems(sql)
                    self.assertEqual(len(found), 1, found)
                    self.assertTrue(found[0].startswith(f"{rel}:{line}: {expected}"), found)

            for name, sql in (
                ("guarded NOT VALID", block(guard.format(f"{check} NOT VALID;"))),
                ("executed NOT VALID", block("EXECUTE '" + check.replace("'", "''") + " NOT VALID';")),
                ("ignore comment", block(f"-- squawk-ignore constraint-missing-not-valid\n  {check};")),
                ("table created in the same file", f"CREATE TABLE event_store (guild_id TEXT);\n{block(check + ';')}"),
                ("statement only in a string", block(f"RAISE NOTICE '%', $q${check};$q$;")),
                ("grants", block("EXECUTE format('GRANT SELECT ON %I.members TO app', current_schema());")),
                ("batched commits", "-- no-transaction\n" + block("DELETE FROM a; COMMIT;")),
            ):
                with self.subTest(accepted=name):
                    self.assertEqual(problems(sql), [])

            concurrent = problems("-- no-transaction\n" + block("CREATE INDEX CONCURRENTLY i ON tickets (id);"))
            self.assertIn("[ban-concurrent-index-creation-in-transaction]", concurrent[0])

            # Each statement of a block is read on its own, so the finding names the right column.
            volatile = problems(
                block(
                    "ALTER TABLE small ADD COLUMN a INT;\n"
                    "  ALTER TABLE event_store ADD COLUMN b UUID DEFAULT gen_random_uuid();"
                )
            )
            self.assertEqual(len(volatile), 1, volatile)
            self.assertIn("[large-table-volatile-default] ADD COLUMN 'b' on large table 'event_store'", volatile[0])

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
                "ALTER TABLE event_store ADD COLUMN rand_key TEXT DEFAULT coalesce(null, concat('a', ',', random()::text));\n"
                "ALTER TABLE event_store ADD COLUMN samples FLOAT8[] DEFAULT ARRAY[0.0, random()];\n"
                "ALTER TABLE event_store ADD COLUMN sparse FLOAT8[] DEFAULT ARRAY[NULL, random()];\n"
                "ALTER TABLE event_store ADD COLUMN quoted_id UUID DEFAULT pg_catalog.\"gen_random_uuid\"();\n",
                encoding="utf-8",
            )
            nested_problems = linter.check_large_table_indexes([bad_nested], root)
            self.assertEqual(len(nested_problems), 5, nested_problems)
            self.assertTrue(all("[large-table-volatile-default]" in p for p in nested_problems))

            good_const = "crates/cutover/migrations/0910_const_default.sql"
            (root / good_const).write_text(
                "ALTER TABLE event_store ADD COLUMN flag BOOLEAN NOT NULL DEFAULT FALSE;\n"
                "ALTER TABLE event_store ADD COLUMN literal_txt TEXT NOT NULL DEFAULT 'gen_random_uuid()';\n"
                "ALTER TABLE event_store ADD COLUMN seen_at TIMESTAMPTZ NOT NULL DEFAULT now();\n"
                "ALTER TABLE event_store ADD COLUMN weights FLOAT8[] NOT NULL DEFAULT ARRAY[0.0, 1.0];\n"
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

            state = linter.SchemaState()
            state.run_file(
                "CREATE UNLOGGED TABLE scratch_box (id BIGINT);\n"
                "CREATE UNIQUE INDEX idx_scratch ON scratch_box (id);\n"
                "CREATE INDEX ON scratch_box (id);\n"
            )
            self.assertEqual(
                sorted(state.defs),
                [
                    ("index", "public", "idx_scratch"),
                    ("index", "public", "scratch_box_id_idx"),
                    ("table", "public", "scratch_box"),
                ],
            )

    def test_last_20_good_migrations_pass_all_rules(self):
        raw = (ROOT / "migrations.lock").read_text(encoding="utf-8")
        lock = intake.expect_object(intake.parse_json(raw), label="migrations.lock")
        migrations = intake.require_object(lock, "migrations", label="migrations.lock")

        def mig_num(path: str) -> int:
            match = re.search(r"/([0-9]{4})_", path)
            if match is None:
                raise ValueError(f"migrations.lock has an invalid migration path: {path}")
            return int(match.group(1))

        last_20 = sorted(intake.field_names(migrations), key=mig_num)[-20:]
        self.assertEqual(len(last_20), 20)
        start = time.monotonic()
        squawk_problems = linter.run_squawk(last_20, ROOT)
        index_problems = linter.check_large_table_indexes(last_20, ROOT)
        rollback_problems = []
        for rel in last_20:
            sql = (ROOT / rel).read_text(encoding="utf-8")
            # 0511 deliberately renames member_leaderboard_opt_outs only with its
            # guarded replacement security_barrier view, runtime grants, and ack.
            found = _rollback_findings_for_migration(rel, sql)
            if found:
                rollback_problems.append((rel, found))
        elapsed = time.monotonic() - start
        self.assertLess(elapsed, 5.0, f"last 20 took {elapsed:.2f}s")
        self.assertEqual(squawk_problems, [], f"squawk failures on last 20: {squawk_problems}")
        self.assertEqual(index_problems, [], f"index failures on last 20: {index_problems}")
        self.assertEqual(rollback_problems, [], f"rollback failures on last 20: {rollback_problems}")


WEB_SQL = """CREATE SCHEMA IF NOT EXISTS web_v1;
CREATE OR REPLACE FUNCTION web_v1._iso(t timestamptz) RETURNS text
  LANGUAGE sql IMMUTABLE STRICT AS $fn$ SELECT to_char(t, 'YYYY') $fn$;
CREATE OR REPLACE VIEW web_v1.members AS SELECT 1 AS member_id;
CREATE OR REPLACE VIEW web_v1.upcoming_events AS SELECT 1 AS event_id, 2 AS starts_at;
CREATE OR REPLACE VIEW web_v1.next_event AS
SELECT ue.* FROM web_v1.upcoming_events ue ORDER BY ue.starts_at LIMIT 1;
UPDATE web_contract_meta SET contract_version = '1.3' WHERE singleton AND contract_version = '1.2';
"""
NEW_MEMBERS = "CREATE OR REPLACE VIEW web_v1.members AS SELECT 2 AS member_id"
MEMBERS_EDITED = WEB_SQL.replace("SELECT 1 AS member_id", "SELECT 2 AS member_id")
VERSION_EDITED = WEB_SQL + (
    "UPDATE web_contract_meta SET contract_version = '1.4' WHERE singleton AND contract_version = '1.3';\n"
)
VIEW_ADDED = WEB_SQL + "CREATE OR REPLACE VIEW web_v1.extra AS SELECT 5 AS n;\n"
GRANT = "GRANT SELECT ON web_v1.members TO app;\n"
NEW_ISO = (
    "CREATE OR REPLACE FUNCTION web_v1._iso(t timestamptz) RETURNS text LANGUAGE sql IMMUTABLE STRICT{} "
    "AS $fn$ SELECT to_char(t, 'YYYY') $fn$;"
)
VIEW_GUARD = (
    "EXISTS (SELECT FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace "
    "WHERE n.nspname = web AND c.relname = view_name)"
)
REPLACE_IN_LOOP = (
    "EXECUTE format('CREATE OR REPLACE VIEW %I.%I AS ', web, view_name) "
    "|| replace(definition, 'web_v1', quote_ident(web));"
)


def do_block(body):
    return f"DO $m$ BEGIN {body} END $m$;"


def view_loop(body, rows="('members', $v$SELECT 2 AS member_id$v$)"):
    """The 0515_two_rank_web_views.sql shape."""
    return (
        "DO $m$ DECLARE web text := CASE current_schema() WHEN 'public' THEN 'web_v1' "
        "ELSE current_schema() || '_web_v1' END; view_name text; definition text; "
        f"BEGIN FOR view_name, definition IN VALUES {rows} LOOP {body} END LOOP; END $m$;"
    )


LEGACY_HIDE_VIEW_MIGRATION = "crates/cutover/migrations/0511_leaderboard_hide_sources.sql"
LEGACY_HIDE_TABLE = "member_leaderboard_opt_outs"
LEGACY_HIDE_PRIVS = frozenset(("select", "insert", "delete"))
LEGACY_HIDE_QUERY = (
    "select guild_id, member_id, opted_out_at from leaderboard_hides "
    "where source = 'discord' and (select case when current_query() in ("
    "'SELECT EXISTS (SELECT FROM member_leaderboard_opt_outs WHERE guild_id = $1 AND member_id = $2)', "
    "'DELETE FROM member_leaderboard_opt_outs WHERE guild_id = $1 AND member_id = $2') "
    "then true else concat('this release cannot apply every leaderboard hide')::boolean end)"
)
_DO_BLOCK_RE = re.compile(r"^DO\s+(?:LANGUAGE\s+\w+\s+)?(\$(?:[A-Za-z_]\w*)?\$.*)\s*$", re.I | re.S)
_IF_RUNTIME_ROLE_RE = re.compile(
    r"^BEGIN\s+IF\s+EXISTS\s*\(\s*SELECT\s+FROM\s+pg_roles\s+WHERE\s+rolname\s*=\s*'two_bot_runtime'\s*\)"
    r"\s+THEN\s+(.*?)\s*END\s+IF\s*;\s*END\s*;?\s*$",
    re.I | re.S,
)
_VIEW_GRANT_RE = re.compile(
    r"^GRANT\s+(.+?)\s+ON\s+(?:TABLE\s+)?(?:public\.)?member_leaderboard_opt_outs\s+TO\s+two_bot_runtime$",
    re.I | re.S,
)
_VIEW_REVOKE_RE = re.compile(
    r"^REVOKE\s+(.+?)\s+ON\s+(?:TABLE\s+)?(?:public\.)?member_leaderboard_opt_outs\s+FROM\s+(?:two_bot_runtime|public)$",
    re.I | re.S,
)


def _has_comment_rollback_ack(sql: str, name: str) -> bool:
    """True only when a SQL comment (never a literal or quoted text) acknowledges name."""
    target = name.lower()
    pos = 0
    while True:
        token = rollback_safe.LITERAL_OR_COMMENT_RE.search(sql, pos)
        if not token:
            return False
        pos = token.end()
        text = token.group()
        if text == "/*":
            depth = 1
            for mark in re.compile(r"/\*|\*/").finditer(sql, pos):
                depth += 1 if mark.group() == "/*" else -1
                if depth == 0:
                    comment = sql[token.start() : mark.end()]
                    pos = mark.end()
                    break
            else:
                comment = sql[token.start() :]
                pos = len(sql)
        elif text.startswith("--"):
            comment = text
        else:
            continue
        if any(match.group(1).strip('"').lower() == target for match in rollback_safe.ACK.finditer(comment)):
            return True


def _expand_view_privs(raw: str) -> set[str]:
    privs: set[str] = set()
    for part in raw.split(","):
        token = " ".join(part.strip().lower().split())
        if token in ("all", "all privileges"):
            privs.update(LEGACY_HIDE_PRIVS)
        elif token:
            privs.add(token)
    return privs


def _has_runtime_view_grants(sql: str) -> bool:
    """Require real GRANT SELECT, INSERT, DELETE (never REVOKE/EXECUTE/function-body) for two_bot_runtime."""
    granted: set[str] = set()
    for raw_stmt in linter.split_top_level_statements(linter.strip_sql_comments(sql)):
        stmt = raw_stmt.strip().rstrip(";").strip()
        if not stmt:
            continue
        inner_stmts = [stmt]
        do_match = _DO_BLOCK_RE.fullmatch(stmt)
        if do_match:
            body = linter.unquote_literal(do_match.group(1).strip())
            if body is None:
                continue
            cleaned_body = linter.strip_sql_comments(body).strip()
            if_match = _IF_RUNTIME_ROLE_RE.fullmatch(cleaned_body)
            if not if_match:
                continue
            inner_stmts = [s.strip().rstrip(";").strip() for s in linter.split_top_level_statements(if_match.group(1))]
        for inner in inner_stmts:
            if not inner:
                continue
            grant_m = _VIEW_GRANT_RE.fullmatch(inner)
            if grant_m:
                granted.update(_expand_view_privs(grant_m.group(1)))
                continue
            revoke_m = _VIEW_REVOKE_RE.fullmatch(inner)
            if revoke_m:
                granted.difference_update(_expand_view_privs(revoke_m.group(1)))
    return LEGACY_HIDE_PRIVS.issubset(granted)


class _SchemaSnapshot(Protocol):
    @property
    def defs(self) -> Mapping[tuple[str, ...], object]: ...


def _has_guarded_hide_view(state: _SchemaSnapshot) -> bool:
    view = state.defs.get(("view", "public", LEGACY_HIDE_TABLE))
    if not isinstance(view, linter.ViewSpec):
        return False
    if view.kind != "view" or ("security_barrier", "true") not in view.options:
        return False
    if view.query_norm != LEGACY_HIDE_QUERY:
        return False
    for priv in LEGACY_HIDE_PRIVS:
        acl = state.defs.get(("acl", f"table public.{LEGACY_HIDE_TABLE}", "two_bot_runtime", priv))
        if acl in ("grant", "grant with option"):
            continue
        if (
            isinstance(acl, linter.Unproven)
            and acl.was is None
            and "IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime')" in acl.reason
        ):
            continue
        return False
    return True


def _has_legacy_leaderboard_hide_view(sql: str) -> bool:
    """True only when 0511 acknowledges the rename and installs the guarded replacement view with runtime ACLs."""
    if not _has_comment_rollback_ack(sql, LEGACY_HIDE_TABLE):
        return False
    state = linter.SchemaState()
    state.run_file(sql)
    return _has_guarded_hide_view(state) and _has_runtime_view_grants(sql)


def _rollback_findings_for_migration(rel: str, sql: str):
    """Filter 0511's intentional rename only when the guarded replacement view and grants are intact."""
    allow_rename = rel == LEGACY_HIDE_VIEW_MIGRATION and _has_legacy_leaderboard_hide_view(sql)
    return [
        item
        for item in rollback_safe.findings(sql)
        if not (allow_rename and item == ("drop", LEGACY_HIDE_TABLE))
    ]


class LegacyLeaderboardHideViewGuardTests(unittest.TestCase):
    def setUp(self):
        self.real_0511 = (ROOT / LEGACY_HIDE_VIEW_MIGRATION).read_text(encoding="utf-8")

    def test_real_0511_passes(self):
        self.assertEqual(_rollback_findings_for_migration(LEGACY_HIDE_VIEW_MIGRATION, self.real_0511), [])

    def test_bare_rename_and_spoofs_are_refused(self):
        bare = (
            "-- rollback-safe-drop: member_leaderboard_opt_outs\n"
            "ALTER TABLE member_leaderboard_opt_outs RENAME TO leaderboard_hides;\n"
        )
        view_sql = f"CREATE VIEW member_leaderboard_opt_outs WITH (security_barrier = true) AS {LEGACY_HIDE_QUERY};\n"
        grant_sql = (
            "DO $$\nBEGIN\n"
            "  IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN\n"
            "    GRANT SELECT, INSERT, DELETE ON member_leaderboard_opt_outs TO two_bot_runtime;\n"
            "  END IF;\nEND\n$$;\n"
        )
        refused = {
            "bare rename": bare,
            "missing ack": self.real_0511.replace("-- rollback-safe-drop: member_leaderboard_opt_outs", ""),
            "quoted ack": (
                "SELECT '-- rollback-safe-drop: member_leaderboard_opt_outs';\n"
                "ALTER TABLE member_leaderboard_opt_outs RENAME TO leaderboard_hides;\n"
                + view_sql
                + grant_sql
            ),
            "missing security_barrier": self.real_0511.replace("WITH (security_barrier = true) ", ""),
            "missing current_query guard": self.real_0511.replace("current_query()", "'x'"),
            "missing source discord": self.real_0511.replace("source = 'discord'", "true"),
            "legacy read allowed": self.real_0511.replace(
                "concat('this release cannot apply every leaderboard hide')::boolean", "true::boolean"
            ),
            "extra allowed query": self.real_0511.replace("current_query() IN (", "current_query() IN ('SELECT 1', "),
            "missing grants": bare + view_sql,
            "revoke in do block": bare
            + view_sql
            + grant_sql.replace("GRANT SELECT, INSERT, DELETE", "REVOKE SELECT, INSERT, DELETE").replace(
                " TO ", " FROM "
            ),
            "execute string grant": bare
            + view_sql
            + (
                "DO $$\nBEGIN\n"
                "  IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN\n"
                "    EXECUTE 'GRANT SELECT, INSERT, DELETE ON member_leaderboard_opt_outs TO two_bot_runtime';\n"
                "  END IF;\nEND\n$$;\n"
            ),
            "grant then revoke": self.real_0511
            + "\nREVOKE DELETE ON member_leaderboard_opt_outs FROM two_bot_runtime;\n",
            "view in line comment": bare + "\n".join(f"-- {line}" for line in view_sql.splitlines()) + "\n" + grant_sql,
            "view in block comment": bare + f"/* {view_sql} */\n" + grant_sql,
            "view in string literal": bare + f"SELECT '{view_sql.replace(chr(39), chr(39)*2)}';\n" + grant_sql,
            "view after apostrophe in literal": bare
            + f"SELECT 'it''s {view_sql.replace(chr(39), chr(39)*2)}';\n"
            + grant_sql,
            "view in function body": bare
            + f"CREATE FUNCTION spoof() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE $q${view_sql}$q$; END; $$;\n"
            + grant_sql,
            "view in conditional do block": bare
            + f"DO $$ BEGIN IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN {view_sql} END IF; END $$;\n"
            + grant_sql,
            "view dropped after create": self.real_0511 + "\nDROP VIEW member_leaderboard_opt_outs;\n",
            "extra unrelated drop": self.real_0511 + "\nDROP TABLE members;\n",
        }
        for label, sql in refused.items():
            with self.subTest(label):
                self.assertNotEqual(_rollback_findings_for_migration(LEGACY_HIDE_VIEW_MIGRATION, sql), [])

    def test_wrong_filename_is_refused(self):
        self.assertNotEqual(
            _rollback_findings_for_migration("crates/cutover/migrations/0512_other.sql", self.real_0511),
            [],
        )


class UnappliedDefinitionTests(unittest.TestCase):
    """Each verdict here was checked against PostgreSQL 18: migrated database versus the edited file."""

    def gaps(self, before, after, *migrations):
        return linter.unapplied_definitions("sql/web_v1.sql", before, after, migrations)[0]

    def check(self, before, after, refused=(), accepted=()):
        for sql in refused:
            with self.subTest(refused=sql):
                self.assertNotEqual(self.gaps(before, after, sql), [])
        for sql in accepted:
            with self.subTest(accepted=sql):
                self.assertEqual(self.gaps(before, after, sql), [])

    def test_view_comments_follow_removal_and_retirement(self):
        view = "CREATE VIEW web_v1.upcoming AS SELECT 1 AS id;"
        before = view + "COMMENT ON VIEW web_v1.upcoming IS 'Current';"
        self.check(before, view, refused=["SELECT 1;", "COMMENT ON VIEW web_v1.upcoming IS 'NULL';"],
                   accepted=["COMMENT ON VIEW web_v1.upcoming IS NULL;"])
        self.check(before, "", refused=["DROP VIEW web_v1.other;"], accepted=["DROP VIEW web_v1.upcoming;"])

    def test_a_replacement_that_may_not_run_is_refused(self):
        self.check(
            WEB_SQL,
            MEMBERS_EDITED,
            refused=[
                do_block(f"IF false THEN EXECUTE '{NEW_MEMBERS}'; END IF;"),
                do_block(f"IF false THEN {NEW_MEMBERS}; END IF;"),
                do_block(f"IF true THEN NULL; ELSE {NEW_MEMBERS}; END IF;"),
                do_block(f"IF current_schema() = 'public' THEN RETURN; END IF; EXECUTE '{NEW_MEMBERS}';"),
                do_block(f"BEGIN EXECUTE '{NEW_MEMBERS}'; PERFORM 1/0; EXCEPTION WHEN others THEN NULL; END;"),
                do_block(f"FOR i IN 1..0 LOOP {NEW_MEMBERS}; END LOOP;"),
                do_block(f"WHILE false LOOP {NEW_MEMBERS}; END LOOP;"),
                do_block(f"CASE 1 WHEN 2 THEN {NEW_MEMBERS}; ELSE NULL; END CASE;"),
                do_block(f"<<b>> BEGIN EXIT b; {NEW_MEMBERS}; END;"),
                do_block(f"EXECUTE '{NEW_MEMBERS}' || ' WHERE false';"),
                do_block(f"IF to_regclass('web_v1.members') IS NULL THEN {NEW_MEMBERS}; END IF;"),
                f"CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $f$ BEGIN EXECUTE '{NEW_MEMBERS}'; END $f$;",
                view_loop(f"IF false AND {VIEW_GUARD} THEN {REPLACE_IN_LOOP} END IF;"),
                view_loop(f"web := 'other'; {REPLACE_IN_LOOP}"),
                view_loop(REPLACE_IN_LOOP.replace("replace(definition,", "replace('SELECT 1 AS member_id',")),
                view_loop(REPLACE_IN_LOOP, "('next_event', 'SELECT 1'), ('members', 'SELECT 2 AS member_id') LIMIT 1"),
            ],
            accepted=[
                f"{NEW_MEMBERS};",
                do_block(f"{NEW_MEMBERS};"),
                do_block(f"EXECUTE '{NEW_MEMBERS}';"),
                do_block(f"IF to_regclass('web_v1.members') IS NOT NULL THEN {NEW_MEMBERS}; END IF;"),
                view_loop(REPLACE_IN_LOOP),
                view_loop(f"IF {VIEW_GUARD} THEN {REPLACE_IN_LOOP} END IF;"),
            ],
        )

    def test_a_view_guard_does_not_create_a_new_view(self):
        create = "CREATE OR REPLACE VIEW web_v1.extra AS SELECT 5 AS n;"
        self.check(
            WEB_SQL,
            VIEW_ADDED,
            refused=[
                view_loop(f"IF {VIEW_GUARD} THEN {REPLACE_IN_LOOP} END IF;", "('extra', $v$SELECT 5 AS n$v$)"),
                do_block(f"IF to_regnamespace('nope') IS NOT NULL THEN {create} END IF;"),
            ],
            accepted=[
                do_block(f"IF to_regnamespace('web_v1') IS NOT NULL THEN {create} END IF;"),
                do_block(f"IF EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = 'web_v1') THEN {create} END IF;"),
            ],
        )

    def test_a_replacement_that_is_undone_later_is_refused(self):
        self.check(
            WEB_SQL,
            MEMBERS_EDITED,
            refused=[
                f"{NEW_MEMBERS};\n{undo}"
                for undo in (
                    NEW_MEMBERS.replace("2 AS", "1 AS") + ";",
                    "ALTER VIEW web_v1.members RENAME TO members_x;",
                    "ALTER TABLE web_v1.members RENAME TO members_x;",
                    "ALTER SCHEMA web_v1 RENAME TO web_v9;",
                    "DROP SCHEMA web_v1 CASCADE;",
                    do_block("EXECUTE 'DROP VIEW web_v1.' || (SELECT 'members');"),
                )
            ]
            + [
                f"SAVEPOINT s; {NEW_MEMBERS}; ROLLBACK TO SAVEPOINT s;",
                'CREATE OR REPLACE VIEW web_v1."Members" AS SELECT 2 AS member_id;',
                "SET LOCAL search_path = web_v1; CREATE OR REPLACE TEMP VIEW members AS SELECT 2 AS member_id;",
            ],
            accepted=[do_block("IF current_user = 'app' THEN DROP VIEW web_v1.members; END IF;") + f"\n{NEW_MEMBERS};"],
        )

    def test_a_change_to_a_definition_the_file_leaves_alone_is_refused_for_the_whole_change(self):
        before = WEB_SQL + GRANT
        after = before.replace("ORDER BY ue.starts_at LIMIT 1", "ORDER BY ue.starts_at DESC LIMIT 1")
        next_event = (
            "CREATE OR REPLACE VIEW web_v1.next_event AS "
            "SELECT ue.* FROM web_v1.upcoming_events ue ORDER BY ue.starts_at DESC LIMIT 1;\n"
        )
        upcoming = "CREATE VIEW web_v1.upcoming_events AS SELECT 1 AS event_id, 2 AS starts_at;\n"
        old_members = "CREATE VIEW web_v1.members AS SELECT 1 AS member_id;\n"
        moved = f"ALTER VIEW web_v1.members RENAME TO moved; {old_members}"
        unresolved = "EXECUTE 'CREATE VIEW ' || (SELECT 'public') || '.unrelated AS SELECT 1';"
        refused = [
            f"{NEW_MEMBERS};\n",
            do_block(f"IF 1 = 1 THEN {NEW_MEMBERS}; END IF;"),
            do_block("EXECUTE '" + NEW_MEMBERS.replace("web_v1", "' || (SELECT 'web_v1') || '") + "';"),
            # SQL the linter cannot resolve does not hide the change that ran before it.
            f"{NEW_MEMBERS};\n" + do_block(unresolved),
            do_block(f"IF 1 = 1 THEN {NEW_MEMBERS}; {unresolved} END IF;"),
            # The privileges stay with the renamed view.
            moved,
        ]
        accepted = [do_block(unresolved), moved + GRANT]
        self.check(before, after, [sql + next_event for sql in refused], [sql + next_event for sql in accepted])
        for sql in refused:
            with self.subTest(split_commit=sql):
                gaps, _ = linter.unapplied_definitions("f", before, after, [sql + next_event], whole_change=False)
                self.assertEqual(gaps, [])

        # CASCADE also drops next_event, which reads upcoming_events.
        dropped = f"{NEW_MEMBERS};\nDROP VIEW web_v1.upcoming_events CASCADE;\n{upcoming}"
        self.check(WEB_SQL, MEMBERS_EDITED, [dropped], [dropped + next_event.replace(" DESC", "")])

    def test_a_star_view_is_replaced_after_the_view_it_reads(self):
        upcoming = (
            "CREATE OR REPLACE VIEW web_v1.upcoming_events AS "
            "SELECT 1 AS event_id, 2 AS starts_at, 3 AS extra;\n"
        )
        next_event = (
            "CREATE OR REPLACE VIEW web_v1.next_event AS "
            "SELECT ue.* FROM web_v1.upcoming_events ue ORDER BY ue.starts_at LIMIT 1;\n"
        )
        self.check(
            WEB_SQL,
            WEB_SQL.replace("2 AS starts_at;", "2 AS starts_at, 3 AS extra;"),
            refused=[upcoming, next_event + upcoming],
            accepted=[upcoming + next_event],
        )

    def test_function_options_are_part_of_the_function(self):
        option = " SET search_path = pg_catalog, pg_temp"
        self.check(
            WEB_SQL,
            WEB_SQL.replace("STRICT AS", f"STRICT{option} AS"),
            refused=[
                NEW_ISO.format(""),
                NEW_ISO.format(" SET search_path = pg_catalog, public"),
                NEW_ISO.format(option) + " ALTER FUNCTION web_v1._iso(timestamptz) RESET ALL;",
            ],
            accepted=[NEW_ISO.format(option)],
        )
        # Another argument type adds an overload and leaves the old function for the views that call it.
        self.check(
            WEB_SQL,
            WEB_SQL.replace("_iso(t timestamptz)", "_iso(t timestamp)"),
            refused=[NEW_ISO.format("").replace("(t timestamptz)", "(t timestamp)")],
        )

    def test_contract_version_update_must_match_the_version_before_it(self):
        update = "UPDATE web_contract_meta SET contract_version = '1.4'"
        self.check(
            WEB_SQL,
            VERSION_EDITED,
            refused=[
                f"{update} WHERE singleton AND contract_version = '1.2';",
                f"{update} WHERE contract_version IN ('1.0', '1.1');",
                f"{update} WHERE NOT singleton;",
                f"SELECT '{update.replace(chr(39), chr(39) * 2)}';",
                f"{update}; INSERT INTO web_contract_meta (contract_version) VALUES ('1.3') "
                "ON CONFLICT (singleton) DO UPDATE SET contract_version = EXCLUDED.contract_version;",
            ],
            accepted=[f"{update} WHERE singleton AND contract_version = '1.3';", f"{update};"],
        )

    def test_grants_are_compared_by_object_privilege_and_grantee(self):
        self.check(
            WEB_SQL + GRANT,
            WEB_SQL,
            refused=[
                "GRANT USAGE ON SCHEMA web_v1 TO app;",
                "REVOKE SELECT ON web_v1.members FROM ops;",
                "REVOKE INSERT ON web_v1.members FROM app;",
                "REVOKE SELECT ON web_v1.next_event FROM app;",
            ],
            accepted=["REVOKE SELECT ON web_v1.members FROM app;", "REVOKE ALL ON TABLE web_v1.members FROM app;"],
        )
        self.check(
            WEB_SQL,
            MEMBERS_EDITED + GRANT,
            refused=[
                f"{NEW_MEMBERS};",
                f"{NEW_MEMBERS}; GRANT SELECT ON web_v1.members TO ops;",
                f"{NEW_MEMBERS}; {GRANT} REVOKE ALL ON ALL TABLES IN SCHEMA web_v1 FROM app;",
            ],
            accepted=[f"{NEW_MEMBERS}; {GRANT}"],
        )
        recreated = "DROP VIEW web_v1.members; CREATE VIEW web_v1.members AS SELECT 2 AS member_id;"
        self.check(WEB_SQL + GRANT, MEMBERS_EDITED + GRANT, refused=[recreated], accepted=[f"{recreated} {GRANT}"])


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

    def _add_migration(self, rel: str, sql: str, *, stage: bool = True) -> None:
        (self.root / rel).write_text(sql, encoding="utf-8")
        self.lock_entries[rel] = {
            "sha256": sha256(sql.encode()),
            "justification": f"Test migration {rel}.",
        }
        self._write_lock()
        if stage:
            run("git", "add", rel, "migrations.lock", cwd=self.root)

    def _commit(self, msg="test"):
        start = time.monotonic()
        res = run("git", "commit", "-m", msg, cwd=self.root, check=False)
        return res, time.monotonic() - start

    def _ci_check(self, base_ref: str):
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

    def _edit_web_sql(self, old, new):
        for rel in ("sql/web_v1.sql", "crates/store/sql/web_v1.sql"):
            text = (self.root / rel).read_text(encoding="utf-8")
            self.assertIn(old, text)
            (self.root / rel).write_text(text.replace(old, new), encoding="utf-8")
            run("git", "add", rel, cwd=self.root)

    def _assert_refused(self, expected: str) -> None:
        res, _ = self._commit("refused")
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn(expected, res.stderr)
        ci = self._ci_check(self.base_sha)
        self.assertNotEqual(ci.returncode, 0)
        self.assertIn(expected, ci.stderr)

    def _assert_accepted(self):
        res, _ = self._commit("accepted")
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        ci = self._ci_check(self.base_sha)
        self.assertEqual(ci.returncode, 0, ci.stdout + ci.stderr)

    def test_a_replacement_that_never_runs_is_refused_at_commit_and_in_ci(self):
        self._edit_web_sql("SELECT 1 AS member_id;", "SELECT 2 AS member_id;")
        replace = "EXECUTE 'CREATE OR REPLACE VIEW web_v1.members AS SELECT 2 AS member_id';"
        rel = "crates/cutover/migrations/0002_members.sql"
        self._add_migration(rel, f"DO $m$\nBEGIN\n  IF false THEN\n    {replace}\n  END IF;\nEND\n$m$;\n")
        self._assert_refused("view web_v1.members cannot be verified")
        self._add_migration(rel, f"DO $m$\nBEGIN\n  {replace}\nEND\n$m$;\n")
        self._assert_accepted()

    def test_unsafe_sql_in_a_do_block_is_refused_at_commit_and_in_ci(self):
        rel = "crates/cutover/migrations/0002_check.sql"
        check = "ALTER TABLE event_store ADD CONSTRAINT probe_c CHECK (event_type <> '')"
        guard = "IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'probe_c') THEN"
        self._add_migration(rel, f"DO $$ BEGIN\n  {check};\nEND $$;\n")
        self._assert_refused(f"{rel}:2: [constraint-missing-not-valid]")
        self._add_migration(rel, f"DO $$ BEGIN\n  {guard}\n    {check};\n  END IF;\nEND $$;\n")
        self._assert_refused(f"{rel}:3: [constraint-missing-not-valid]")
        self._add_migration(rel, f"DO $$ BEGIN\n  {guard}\n    {check} NOT VALID;\n  END IF;\nEND $$;\n")
        self._assert_accepted()

    def test_a_drop_after_a_string_with_a_comment_marker_is_refused_at_commit_and_in_ci(self):
        rel = "crates/cutover/migrations/0002_drop.sql"
        drop = "ALTER TABLE members DROP COLUMN live_col;"
        for sql in (
            f"SELECT '--'; {drop}\n",
            f"SELECT '/*'; {drop} SELECT '*/';\n",
            f"SELECT $é$--$é$; {drop}\n",
            f"SELECT E'hello'\n'it\\'s --'; {drop}\n",
            "ALTER TABLE members ADD COLUMN delimiter text DEFAULT E'\\x3b', DROP COLUMN live_col;\n",
            "ALTER TABLE members ADD COLUMN delimiter text DEFAULT E'\\073', DROP COLUMN live_col;\n",
        ):
            self._add_migration(rel, sql)
            self._assert_refused("[production-read-incompatible] drops, renames or tightens 'live_col'")
        self._add_migration(rel, f"-- rollback-safe-drop: live_col\nSELECT '--'; {drop}\n")
        self._assert_accepted()

    def test_every_clause_after_a_separator_in_a_value_is_refused_at_commit_and_in_ci(self):
        rel = "crates/cutover/migrations/0002_drop.sql"
        dropped = "[production-read-incompatible] drops, renames or tightens 'live_col'"
        for clauses, problem in (
            ("ADD COLUMN sep text DEFAULT ';', DROP COLUMN live_col", dropped),
            ("ALTER COLUMN sep SET DEFAULT ';', DROP COLUMN live_col", dropped),
            ("ADD COLUMN sep text DEFAULT ';', ADD COLUMN n text NOT NULL",
             "[production-read-incompatible] new NOT NULL column 'n' has no DEFAULT"),
            ("ALTER COLUMN sep SET DEFAULT '(', DROP COLUMN unused_col, DROP COLUMN live_col", dropped),
        ):
            with self.subTest(clauses=clauses):
                self._add_migration(rel, f"ALTER TABLE members {clauses};\n")
                self._assert_refused(problem)

    def test_a_drop_in_concatenated_execute_text_is_refused_at_commit_and_in_ci(self):
        rel = "crates/cutover/migrations/0002_drop.sql"
        for text in (
            "'UPDATE members SET live_col = ''' || 'x' || '/*''; ALTER TABLE members DROP COLUMN live_col'",
            "$q$ALTER TABLE members$q$ || ' DROP COLUMN live_col'",
            "'ALTER TABLE members' || ' DROP COLUMN live_col'",
            "'ALTER TABLE members ADD COLUMN z int DEFAULT ' || n + 1 || ', DROP COLUMN live_col'",
            "'ALTER TABLE members ADD COLUMN z text DEFAULT ' || quote_literal(';') || ', DROP COLUMN live_col'",
            "'ALTER TABLE members ADD COLUMN z text DEFAULT ' || now() - interval '1 day' || ', DROP COLUMN live_col'",
        ):
            with self.subTest(text=text):
                self._add_migration(rel, f"DO $$ BEGIN EXECUTE {text}; END $$;\n")
                self._assert_refused("[production-read-incompatible] drops, renames or tightens 'live_col'")

    def test_embedded_plpgsql_and_execute_helpers(self):
        drop = "ALTER TABLE members DROP COLUMN live_col"
        helper = f"run('{drop}')"
        for sql in (
            f"CREATE FUNCTION retire() RETURNS void LANGUAGE plpgsql AS U&'BEGIN {drop}; END'; SELECT retire();",
            f"DO $$ BEGIN EXECUTE format('SELECT %L', {helper}); END $$;",
            f"DO $$ BEGIN EXECUTE format('SELECT 1 AS %I', {helper}); END $$;",
            f"DO $$ BEGIN EXECUTE format('SELECT 1', {helper}); END $$;",
            f"DO $$ BEGIN EXECUTE 'SELECT ' || quote_literal({helper}); END $$;",
            f"SELECT run('DO LANGUAGE ''plpgsql'' $x$ BEGIN {drop}; END $x$');",
            f"""SELECT run('DO LANGUAGE "plpgsql" $x$ BEGIN {drop}; END $x$');""",
            f"SELECT mk('BEGIN {drop}; END');",
        ):
            self._add_migration("crates/cutover/migrations/0002_drop.sql", sql + "\n")
            staged = run("make", "staged-migrations", cwd=self.root, check=False)
            run("git", "commit", "-q", "--no-verify", "-m", "migration fixture", cwd=self.root)
            rollback = run(
                sys.executable, "scripts/check_migration_rollback_safe.py", "--base", self.base_sha,
                cwd=self.root, check=False,
            )
            for path, result in (("staged", staged), ("rollback", rollback), ("ci", self._ci_check(self.base_sha))):
                with self.subTest(sql=sql, path=path):
                    self.assertEqual(result.returncode, 2 if path == "staged" else 1)
                    self.assertIn("drops, renames or tightens 'live_col'", result.stdout + result.stderr)

    def test_issue_3776_format_and_concat_drops_are_refused_at_commit_and_in_ci(self):
        rel = "crates/cutover/migrations/0002_drop.sql"
        for sql, expected in (
            (
                "DO $$ BEGIN EXECUTE format('ALTER TABLE %I DROP COLUMN live_col', 'members'); END $$;\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "DO $$ BEGIN EXECUTE format('ALTER TABLE %I.members DROP COLUMN live_col', 'public'); END $$;\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "DO $$ BEGIN EXECUTE format('DROP TABLE %I', 'members'); END $$;\n",
                "[production-read-incompatible] drops, renames or tightens 'members'",
            ),
            (
                "DO $$ BEGIN EXECUTE concat('ALTER TABLE members', ' DROP COLUMN live_col'); END $$;\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "DO $$ BEGIN EXECUTE format('ALTER TABLE members DROP COLUMN %I', 'live_col'); END $$;\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "DO $$ BEGIN EXECUTE ('ALTER TABLE members') || ' DROP COLUMN live_col'; END $$;\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "DO $$ BEGIN EXECUTE 'ALTER TABLE members'\n  ' DROP COLUMN live_col'; END $$;\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "CREATE FUNCTION retire_live() RETURNS void LANGUAGE plpgsql AS $$\n"
                "BEGIN\n  ALTER TABLE members DROP COLUMN live_col;\nEND $$;\n"
                "SELECT retire_live();\nDROP FUNCTION retire_live();\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "CREATE PROCEDURE retire_live() LANGUAGE plpgsql AS $$\n"
                "BEGIN\n  ALTER TABLE members DROP COLUMN live_col;\nEND $$;\n"
                "CALL retire_live();\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "CREATE FUNCTION trig_live() RETURNS trigger LANGUAGE plpgsql AS $$\n"
                "BEGIN\n  ALTER TABLE members DROP COLUMN live_col;\n  RETURN NEW;\nEND $$;\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "CREATE FUNCTION retire_live() RETURNS void LANGUAGE sql AS $$\n"
                "  ALTER TABLE members DROP COLUMN live_col;\n$$;\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                'CREATE FUNCTION retire() RETURNS void LANGUAGE "plpgsql" AS $$ '
                "BEGIN ALTER TABLE members DROP COLUMN live_col; END $$; SELECT retire();\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "DO $$ BEGIN EXECUTE 'SELECT $1' USING pg_temp.run('ALTER TABLE members DROP COLUMN live_col'); END $$;\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "CREATE FUNCTION retire() RETURNS void LANGUAGE sql AS 'SELECT 1;'\n"
                " 'ALTER TABLE members DROP COLUMN live_col';\n"
                "SELECT retire();\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "CREATE FUNCTION retire(n int DEFAULT pg_temp.run('ALTER TABLE members DROP COLUMN live_col'))\n"
                "RETURNS int LANGUAGE sql AS $$ SELECT n $$;\n"
                "SELECT retire();\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "DO $$ BEGIN CASE pg_temp.run('ALTER TABLE members DROP COLUMN live_col')\n"
                "WHEN 1 THEN NULL; END CASE; END $$;\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "SELECT pg_temp.run('ALTER TABLE members DROP COLUMN live_col');\n",
                "[production-read-incompatible] drops, renames or tightens 'live_col'",
            ),
            (
                "DO $$ DECLARE q text; BEGIN q := 'ALTER TABLE members'; q := q || ' DROP COLUMN live_col'; EXECUTE q; END $$;\n",
                "[production-read-incompatible] cannot verify rollback safety of dynamic SQL",
            ),
        ):
            with self.subTest(sql=sql):
                self._add_migration(rel, sql)
                self._assert_refused(expected)

        for sql in (
            "DO $$ BEGIN EXECUTE format('ALTER TABLE %I.members ALTER COLUMN live_col DROP DEFAULT', current_schema()); END $$;\n",
            "DO $$ BEGIN EXECUTE concat('ALTER TABLE members', ' ADD COLUMN extra text'); END $$;\n",
        ):
            with self.subTest(accepted=sql):
                self._add_migration(rel, sql)
                self._assert_accepted()

    def test_store_migrations_apply_after_cutover_migrations(self):
        self._edit_web_sql("SELECT 1 AS member_id;", "SELECT 2 AS member_id;")
        (self.root / "crates/store/migrations").mkdir()
        view = "CREATE OR REPLACE VIEW web_v1.members AS SELECT {} AS member_id;\n"
        cutover, store = "crates/cutover/migrations/0003_members.sql", "crates/store/migrations/0002_members.sql"
        self._add_migration(cutover, view.format(2))
        self._add_migration(store, view.format(1))
        self._assert_refused("view web_v1.members")
        self._add_migration(cutover, view.format(1))
        self._add_migration(store, view.format(2))
        self._assert_accepted()

    def test_a_contract_file_can_be_retired_with_its_view(self):
        rel = "sql/retired_view.sql"
        (self.root / rel).write_text("CREATE OR REPLACE VIEW web_v1.retired AS SELECT 1 AS n;\n", encoding="utf-8")
        run("git", "add", rel, cwd=self.root)
        run("git", "commit", "-q", "--no-verify", "-m", "add view", cwd=self.root)
        self.base_sha = run("git", "rev-parse", "HEAD", cwd=self.root).stdout.strip()
        run("git", "rm", "-q", rel, cwd=self.root)
        migration = "crates/cutover/migrations/0002_retire.sql"
        self._add_migration(migration, "DROP VIEW IF EXISTS public.retired;\n")
        self._assert_refused("removed view web_v1.retired was not dropped")
        self._add_migration(migration, "-- rollback-safe-drop: retired\nDROP VIEW web_v1.retired;\n")
        self._assert_accepted()

    def test_an_index_dropped_or_renamed_earlier_can_be_created_again(self):
        for name, sql in {
            "0002_indexes.sql": "CREATE INDEX idx_dropped ON notes (id);\nCREATE INDEX idx_renamed ON notes (id);\n"
            "CREATE INDEX idx_kept ON notes (id);\n",
            "0003_indexes.sql": "DROP INDEX IF EXISTS idx_dropped;\nALTER INDEX idx_renamed RENAME TO idx_other;\n",
        }.items():
            self._add_migration(f"crates/cutover/migrations/{name}", sql)
        run("git", "commit", "-q", "--no-verify", "-m", "history", cwd=self.root)
        self.base_sha = run("git", "rev-parse", "HEAD", cwd=self.root).stdout.strip()

        create = "".join(f"CREATE INDEX IF NOT EXISTS {n} ON notes (body);\n" for n in ("idx_dropped", "idx_renamed"))
        kept = "CREATE INDEX IF NOT EXISTS idx_kept ON notes (body);\n"
        rel, migration = "sql/notes.sql", "crates/cutover/migrations/0004_indexes.sql"
        (self.root / rel).write_text(create + kept, encoding="utf-8")
        run("git", "add", rel, cwd=self.root)
        self._add_migration(migration, create + kept)
        self._assert_refused("idx_kept is a no-op because that index already exists")
        (self.root / rel).write_text(create, encoding="utf-8")
        run("git", "add", rel, cwd=self.root)
        self._add_migration(migration, create)
        self._assert_accepted()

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
