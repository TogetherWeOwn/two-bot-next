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
    def kinds(self, sql: str) -> list[tuple[str, str]]:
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

    def test_view_function_type_drops_and_renames(self):
        self.assertEqual(self.kinds("DROP VIEW IF EXISTS web_v1.rank_counts;"), [("drop", "rank_counts")])
        self.assertEqual(self.kinds("DROP MATERIALIZED VIEW mv_stats;"), [("drop", "mv_stats")])
        self.assertEqual(self.kinds("ALTER VIEW web_v1.rank_counts RENAME TO rank_counts_v2;"), [("drop", "rank_counts")])
        self.assertEqual(self.kinds("ALTER VIEW web_v1.rank_counts RENAME COLUMN rank_key TO rk;"), [("drop", "rank_key")])
        self.assertEqual(self.kinds("DROP FUNCTION IF EXISTS public.live_fn(bigint);"), [("drop", "live_fn")])
        self.assertEqual(self.kinds('DROP FUNCTION IF EXISTS "public"."live_fn"(bigint), other_fn(int) CASCADE;'), [("drop", "live_fn"), ("drop", "other_fn")])
        self.assertEqual(self.kinds("ALTER FUNCTION public.live_fn(bigint) RENAME TO old_fn;"), [("drop", "live_fn")])
        self.assertEqual(self.kinds("ALTER FUNCTION public.live_fn RENAME TO old_fn;"), [("drop", "live_fn")])
        self.assertEqual(self.kinds("DROP TYPE IF EXISTS rank_kind;"), [("drop", "rank_kind")])
        self.assertEqual(self.kinds("ALTER TYPE rank_kind RENAME VALUE 'prospect' TO 'rookie';"), [("drop", "prospect")])

    def test_comment_markers_inside_strings_do_not_hide_a_drop(self):
        drop = "ALTER TABLE t DROP COLUMN a;"
        for sql in (
            f"SELECT '--'; {drop}",
            f"SELECT '/*'; {drop} SELECT '*/';",
            f"SELECT 'it''s --'; {drop}",
            f"SELECT E'\\'--'; {drop}",
            f"SELECT $$--$$; {drop}",
            f"SELECT $q$/*$q$; {drop} SELECT '*/';",
            f"SELECT $é$--$é$; {drop}",
            f"SELECT $a€$/*$a€$; {drop}",
            f"SELECT E'hello'\n'it\\'s --'; {drop}",
            f"SELECT E'hello' -- it's\n  -- one more\n'it\\'s --'; {drop}",
            f"DO $$ BEGIN PERFORM E'hello'\n'it\\'s --'; {drop} END $$;",
            f"DO $$ BEGIN EXECUTE E'SELECT 1; '\n'{drop}'; END $$;",
            f"-- note\r{drop}",
            f'SELECT 1 AS "--"; {drop}',
            f"-- /*\n{drop}\n-- */",
            f"DO $$ BEGIN PERFORM '--'; {drop} END $$;",
            f"DO $$ BEGIN EXECUTE 'SELECT ''--''; {drop}'; END $$;",
            f"DO $$ BEGIN EXECUTE E'-- note\\n{drop}'; END $$;",
            "DO $$ BEGIN EXECUTE 'ALTER TABLE t DROP /* old */ COLUMN a'; END $$;",
        ):
            with self.subTest(sql=sql):
                self.assertEqual(self.kinds(sql), [("drop", "a")])

    def test_comments_in_joined_execute_text(self):
        for expression in (
            "'ALTER TABLE t DROP /* ' || 'old' || ' */ COLUMN a'",
            "'ALTER TABLE t DROP /* ' || current_user || ' */ COLUMN a'",
            "'ALTER TABLE t DROP /* old'\n' */ COLUMN a'",
            "'ALTER TABLE t ' || 'DROP COLUMN a'",
        ):
            with self.subTest(expression=expression):
                self.assertEqual(self.kinds(f"DO $$ BEGIN EXECUTE {expression}; END $$;"), [("drop", "a")])
        for expression in (
            "'SELECT 1 -- ' || 'ALTER TABLE t DROP COLUMN a'",
            "'/* ' || 'ALTER TABLE t DROP COLUMN a' || ' */ SELECT 1'",
        ):
            with self.subTest(expression=expression):
                self.assertEqual(self.kinds(f"DO $$ BEGIN EXECUTE {expression}; END $$;"), [])

    def test_escapes_in_embedded_sql_are_decoded(self):
        drop = "ALTER TABLE t DROP COLUMN a"
        for body in (
            f"{drop}\\x20CASCADE",
            f"{drop}\\040CASCADE",
            f"{drop}\\u0020CASCADE",
            f"{drop}\\U00000020CASCADE",
            f"SELECT \\x27--\\x27; {drop}",
            f"SELECT ''--''; {drop}",
            f"SELECT 1 AS \\xg; {drop}",
        ):
            with self.subTest(body=body):
                sql = f"CREATE FUNCTION f() RETURNS void LANGUAGE SQL AS E'{body}';"
                self.assertEqual(self.kinds(sql), [("drop", "a")])

    def test_a_semicolon_in_double_quotes_does_not_end_a_statement(self):
        for default in ("'\"/*;*/\"'", "'\"--;\"\n'"):
            with self.subTest(default=default):
                sql = f"ALTER TABLE t ADD COLUMN x text DEFAULT {default}, DROP COLUMN a;"
                self.assertEqual(self.kinds(sql), [("drop", "a")])
        self.assertEqual(
            self.kinds("DO $$ BEGIN ALTER TABLE t DROP a; ALTER TABLE t DROP b; END $$;"),
            [("drop", "a"), ("drop", "b")],
        )

    def test_separators_in_string_values_do_not_hide_a_drop(self):
        for value in (
            r"E'\x3b'", r"E'\073'", r"E'\u003b'", r"E'\U0000003b'", r"E'\x28'", r"E'\x29'", r"E'\x2c'", r"E'\x22'",
            "';'", "'('", "$$;$$",
        ):
            alter = f"ALTER TABLE t ADD COLUMN x text DEFAULT {value}, DROP COLUMN a;"
            with self.subTest(value=value):
                self.assertEqual(self.kinds(alter), [("drop", "a")])
                self.assertEqual(self.kinds(f"DO $d$ BEGIN {alter} END $d$;"), [("drop", "a")])
                execute = "EXECUTE '" + alter.replace("'", "''") + "';"
                self.assertEqual(self.kinds(f"DO $d$ BEGIN {execute} END $d$;"), [("drop", "a")])
        for value in (r"E'\x3b'", r"E'\x28'", r"E'add\x3b drop'", r"E'\x3bALTER TABLE'"):
            joined = f"'ALTER TABLE t ADD COLUMN x text DEFAULT ' || quote_literal({value}) || ', DROP COLUMN a'"
            with self.subTest(joined=joined):
                self.assertEqual(self.kinds(f"DO $d$ BEGIN EXECUTE {joined}; END $d$;"), [("drop", "a")])
        two = r"DO $d$ BEGIN EXECUTE E'ALTER TABLE t DROP a\x3b ALTER TABLE t DROP b'; END $d$;"
        self.assertEqual(self.kinds(two), [("drop", "a"), ("drop", "b")])

    def test_every_clause_after_a_separator_in_a_value_is_reported(self):
        for clauses, expected in (
            ("ADD COLUMN s text DEFAULT ';', DROP COLUMN a", [("drop", "a")]),
            ("ALTER COLUMN s SET DEFAULT ';', DROP COLUMN a", [("drop", "a")]),
            ("ADD COLUMN s text DEFAULT ';', ADD COLUMN n text NOT NULL", [("not-null", "n")]),
            ("ALTER COLUMN s SET DEFAULT '(', DROP COLUMN a, DROP COLUMN b", [("drop", "a"), ("drop", "b")]),
            ("ALTER COLUMN s SET DEFAULT ')', DROP COLUMN a, DROP COLUMN b", [("drop", "a"), ("drop", "b")]),
        ):
            alter = f"ALTER TABLE t {clauses};"
            execute = "EXECUTE '" + alter.replace("'", "''") + "';"
            for sql in (alter, f"DO $d$ BEGIN {alter} END $d$;", f"DO $d$ BEGIN {execute} END $d$;"):
                with self.subTest(sql=sql):
                    self.assertEqual(self.kinds(sql), expected)

    def test_enum_labels_are_compared_as_written(self):
        for literal, label in (
            ("'$$active$$'", "$$active$$"),
            ("'a--b'", "a--b"),
            ("'a/*x*/b'", "a/*x*/b"),
            ("E'act\\x69ve'", "active"),
            ("$$active$$", "active"),
        ):
            rename = f"ALTER TYPE k RENAME VALUE {literal} TO 'z';"
            with self.subTest(literal=literal):
                self.assertEqual(self.kinds(rename), [("drop", label)])
                self.assertEqual(self.kinds(f"DO $d$ BEGIN {rename} END $d$;"), [("drop", label)])

    def test_real_comments_stay_ignored(self):
        drop = "ALTER TABLE t DROP COLUMN a;"
        for sql in (
            f"-- don't {drop}\nSELECT 'x';",
            f"/* it's\n{drop} */ SELECT 1;",
            f"/* outer /* inner */ {drop} */ SELECT 1;",
            f"SELECT '--'; -- {drop}",
            f"DO $$ BEGIN\n  -- don't {drop}\n  /* {drop} */ NULL;\nEND $$;",
            f"DO $$ BEGIN EXECUTE 'SELECT 1 -- {drop}'; END $$;",
        ):
            with self.subTest(sql=sql):
                self.assertEqual(self.kinds(sql), [])

    def test_a_drop_in_concatenated_execute_text_is_found(self):
        for text in (
            "'UPDATE t SET a = ''' || 'x' || '/*''; ALTER TABLE t DROP COLUMN a'",
            "$q$ALTER TABLE t$q$ || ' DROP COLUMN a'",
            "'ALTER TABLE t' || ' DROP COLUMN a'",
            "('ALTER TABLE t'::text || E'\\nDROP COLUMN a')",
            "'ALTER TABLE t' /* one */ || -- two\n ' DROP COLUMN a'",
            "'ALTER TABLE ' || quote_ident(t) || ' DROP COLUMN a'",
            "'ALTER TABLE ' || s || '.t DROP COLUMN a' USING 1",
            "'ALTER TABLE t ADD COLUMN s text DEFAULT ' || quote_literal(';') || ', DROP COLUMN a'",
            "'ALTER TABLE t ADD COLUMN s text DEFAULT ' || quote_nullable(';(') || ', DROP COLUMN a'",
            "'ALTER TABLE t' || CASE WHEN x THEN ' ' ELSE '' END || ' DROP COLUMN a'",
        ):
            with self.subTest(text=text):
                self.assertEqual(self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;"), [("drop", "a")])

    def test_an_unknown_part_of_execute_text_does_not_hide_a_drop(self):
        for text in (
            "'ALTER TABLE t DROP COLUMN a' || suffix",
            "'-- note' || chr(10) || 'ALTER TABLE t DROP COLUMN a'",
            "'SELECT 1' || CASE WHEN x THEN '; ALTER TABLE t DROP COLUMN a' END || ' '",
            "'ALTER TABLE t ADD COLUMN b int' || CASE WHEN x THEN ', DROP COLUMN a' ELSE '' END",
            "'-- note' || concat('ALTER TABLE t DROP COLUMN a')",
            "'SELECT ' || n + 1 || '; ALTER TABLE t DROP COLUMN a'",
        ):
            with self.subTest(text=text):
                self.assertEqual(self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;"), [("drop", "a")])

    def test_an_operator_between_joined_strings_does_not_hide_a_drop(self):
        for value in (
            "n + 1",
            "-n * 2 % 3",
            "now() - interval '1 day'",
            "now() AT TIME ZONE 'utc'",
            'x COLLATE "C"',
            "'x' COLLATE \"C\"",
            "'5'::int + n",
            "f(n) - x[1] + CASE WHEN y THEN 1 ELSE 2 END",
        ):
            for text in (
                f"'ALTER TABLE t ADD COLUMN z text DEFAULT ' || {value} || ', DROP COLUMN a'",
                f"'ALTER TABLE t ALTER COLUMN i RESTART WITH ' || {value} || ', DROP COLUMN a' USING n",
            ):
                with self.subTest(text=text):
                    self.assertEqual(self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;"), [("drop", "a")])

    def test_sql_after_joined_text_is_still_read(self):
        for start in (
            "EXECUTE 'SELECT ' || n + 1;",
            "EXECUTE 'SELECT ' || n + 1 INTO x;",
            "EXECUTE 'SELECT $1 + ' || n + 1 USING n;",
            "IF x = 'v' || n + 1 THEN",
            "CASE WHEN x = 'v' || n + 1 THEN",
            "FOR r IN EXECUTE 'SELECT ' || n + 1 LOOP",
        ):
            for drop in (
                "ALTER TABLE t ADD COLUMN b int, DROP COLUMN a;",
                "EXECUTE 'ALTER TABLE t' || ' DROP COLUMN a';",
                "EXECUTE 'ALTER TABLE t ADD COLUMN b int DEFAULT ' || n + 1 || ', DROP COLUMN a';",
            ):
                with self.subTest(start=start, drop=drop):
                    self.assertEqual(self.kinds(f"DO $$ BEGIN {start} {drop} END $$;"), [("drop", "a")])

    def test_deeply_nested_text_is_read_once(self):
        for start, end in (("f(", ")"), ("interval ", "")):
            text = "DROP TABLE a"
            for level in range(40):
                text = f"SELECT $x{level}$x$x{level}$ || {start}$y{level}${text}$y{level}${end}"
            with self.subTest(start=start):
                self.assertEqual(self.kinds(text), [("drop", "a")])

    def test_joining_strings_keeps_what_each_string_alone_shows(self):
        for text, name in (
            ("'ALTER TABLE t DROP COL' || 'UMN a'", "a"),
            ("'ALTER TABLE t DROP COLUMN '\n    || 'a'", "a"),
            ("'/* note ' || x || 'SELECT 1; ALTER TABLE t DROP COLUMN a'", "a"),
            ("'/* note ' || x || 'SELECT 1; ALTER TABLE t DROP COLUMN a; /* done */'", "a"),
            ("'UPDATE t SET b = ''' || x || '; ALTER TABLE t DROP COLUMN a'", "a"),
            ("coalesce(x, 'ALTER TABLE t ALTER b SET DEFAULT ''(') || '''' || (SELECT ', DROP COLUMN a')", "a"),
            # The column is unknown. Reading "column" as its name refuses the migration, because live code has that word.
            ("'ALTER TABLE t DROP COLUMN ' || quote_ident(c)", "column"),
        ):
            with self.subTest(text=text):
                self.assertIn(("drop", name), self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;"))

    def test_concatenated_text_without_a_drop_stays_accepted(self):
        for text in (
            "'ALTER TABLE t' || ' ADD COLUMN a text'",
            "'ALTER TABLE t ADD COLUMN z int DEFAULT ' || n + 1 || ', ADD COLUMN a text'",
        ):
            with self.subTest(text=text):
                self.assertEqual(self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;"), [])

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

    def check(self, sql: str) -> int:
        (Path(self.dir) / MIGRATIONS / "0002_change.sql").write_text(sql)
        run("git", "add", "-A", cwd=self.dir)
        run("git", "commit", "-qm", "change", cwd=self.dir)
        cwd = os.getcwd()
        os.chdir(self.dir)
        try:
            return check.main(["--base", self.base])
        finally:
            os.chdir(cwd)

    def test_a_renamed_and_edited_migration_is_checked(self):
        pending = "CREATE TABLE later (a TEXT, b TEXT, c TEXT, d TEXT);\nCREATE INDEX later_a ON later (a);\n"
        self.assertEqual(self.check(pending), 0)
        self.base = run("git", "rev-parse", "HEAD", cwd=self.dir)
        folder = Path(self.dir) / MIGRATIONS
        (folder / "0002_change.sql").rename(folder / "0003_change.sql")
        (folder / "0003_change.sql").write_text(pending + "ALTER TABLE things DROP COLUMN live_col;\n")
        run("git", "add", "-A", cwd=self.dir)
        run("git", "commit", "-qm", "rename", cwd=self.dir)
        self.assertRegex(run("git", "diff", "--name-status", self.base, "HEAD", cwd=self.dir), r"^R\d")
        cwd = os.getcwd()
        os.chdir(self.dir)
        try:
            self.assertEqual(check.main(["--base", self.base]), 1)
        finally:
            os.chdir(cwd)

    def test_a_search_that_git_could_not_do_is_not_an_unused_name(self):
        with self.assertRaises(subprocess.CalledProcessError):
            check.used_in_base("0" * 39 + "1", "live_col", cwd=self.dir, source_paths=["crates"])

    def test_dropping_a_name_the_live_release_uses_fails(self):
        self.assertEqual(self.check("ALTER TABLE things DROP COLUMN live_col;\n"), 1)

    def test_a_live_drop_after_a_string_with_a_comment_marker_fails(self):
        drop = "ALTER TABLE things DROP COLUMN live_col;"
        self.assertEqual(self.check(f"SELECT '--'; {drop}\n"), 1)
        self.assertEqual(self.check(f"SELECT '/*'; {drop} SELECT '*/';\n"), 1)
        self.assertEqual(self.check(f"-- rollback-safe-drop: live_col\nSELECT '--'; {drop}\n"), 0)

    def test_renaming_an_enum_label_the_live_release_uses_fails(self):
        labels = ("$$active$$", "a--b", "a/*x*/b")
        source = Path(self.dir) / "crates/bot/src/lib.rs"
        for label in labels:
            source.write_text(f"fn q() {{ let _ = \"SELECT '{label}'\"; }}\n")
            run("git", "add", "-A", cwd=self.dir)
            run("git", "commit", "-qm", "use label", cwd=self.dir)
            self.base = run("git", "rev-parse", "HEAD", cwd=self.dir)
            for renamed in labels:
                with self.subTest(live=label, renamed=renamed):
                    sql = f"ALTER TYPE k RENAME VALUE '{renamed}' TO 'z';\n"
                    self.assertEqual(self.check(sql), int(renamed == label))
                run("git", "reset", "-q", "--hard", self.base, cwd=self.dir)

    def test_a_live_drop_in_concatenated_execute_text_fails(self):
        for text in (
            "'UPDATE things SET live_col = ''' || 'x' || '/*''; ALTER TABLE things DROP COLUMN live_col'",
            "$q$ALTER TABLE things$q$ || ' DROP COLUMN live_col'",
            "'ALTER TABLE things' || ' DROP COLUMN live_col'",
            "'ALTER TABLE things ADD COLUMN z int DEFAULT ' || n + 1 || ', DROP COLUMN live_col'",
            "'ALTER TABLE things ADD COLUMN z text DEFAULT ' || now() - interval '1 day' || ', DROP COLUMN live_col'",
        ):
            with self.subTest(text=text):
                sql = f"DO $$ BEGIN EXECUTE {text}; END $$;\n"
                self.assertEqual(self.check(sql), 1)
                self.assertEqual(self.check(f"-- rollback-safe-drop: live_col\n{sql}"), 0)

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

    def test_dropping_view_used_in_live_code_fails(self):
        (Path(self.dir) / "sql").mkdir()
        (Path(self.dir) / "sql/web_v1.sql").write_text("CREATE VIEW web_v1.live_view AS SELECT 1;\n")
        run("git", "add", "-A", cwd=self.dir)
        run("git", "commit", "-qm", "add view", cwd=self.dir)
        self.base = run("git", "rev-parse", "HEAD", cwd=self.dir)
        self.assertEqual(self.check("DROP VIEW IF EXISTS web_v1.live_view;\n"), 1)


if __name__ == "__main__":
    unittest.main()
