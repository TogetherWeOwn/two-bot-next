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
            "'ALTER TABLE t DROP /* old'\n' */ COLUMN a'",
            "'ALTER TABLE t ' || 'DROP COLUMN a'",
        ):
            with self.subTest(expression=expression):
                self.assertEqual(self.kinds(f"DO $$ BEGIN EXECUTE {expression}; END $$;"), [("drop", "a")])
        dynamic_comment = "'ALTER TABLE t DROP /* ' || current_user || ' */ COLUMN a'"
        found = self.kinds(f"DO $$ BEGIN EXECUTE {dynamic_comment}; END $$;")
        self.assertIn(("drop", "a"), found)
        self.assertTrue(any(kind == "unreadable" for kind, _ in found), found)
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
            ("'ready to ship'", "ready to ship"),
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
            "'ALTER TABLE t ADD COLUMN s text DEFAULT ' || quote_literal(';') || ', DROP COLUMN a'",
            "'ALTER TABLE t ADD COLUMN s text DEFAULT ' || quote_nullable(';(') || ', DROP COLUMN a'",
            "'ALTER TABLE ' || quote_ident(s) || '.t DROP COLUMN a' USING 1",
            "'ALTER TABLE t ADD COLUMN s text DEFAULT ' || quote_literal(';(') || ', DROP COLUMN a'",
            "'ALTER TABLE t' || CASE WHEN x THEN ' ' ELSE '' END || ' DROP COLUMN a'",
            "'-- note' || concat(E'\\n', 'ALTER TABLE t DROP COLUMN a')",
        ):
            with self.subTest(text=text):
                self.assertEqual(self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;"), [("drop", "a")])

    def test_an_unknown_part_of_execute_text_does_not_hide_a_drop(self):
        for text in (
            "'-- note' || chr(10) || 'ALTER TABLE t DROP COLUMN a'",
            "'SELECT 1' || CASE WHEN x THEN '; ALTER TABLE t DROP COLUMN a' END || ' '",
            "'ALTER TABLE t ADD COLUMN b int' || CASE WHEN x THEN ', DROP COLUMN a' ELSE '' END",
        ):
            with self.subTest(text=text):
                self.assertEqual(self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;"), [("drop", "a")])
        for text in (
            "'ALTER TABLE ' || s || '.t DROP COLUMN a' USING 1",
            "'ALTER TABLE t DROP COLUMN a' || suffix",
            "'-- note' || unknown_fn('ALTER TABLE t DROP COLUMN a')",
            "'SELECT ' || n + 1 || '; ALTER TABLE t DROP COLUMN a'",
        ):
            with self.subTest(unreadable=text):
                found = self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;")
                self.assertTrue(any(kind == "unreadable" for kind, _ in found), found)

        self.assertEqual(
            self.kinds("SELECT run(replace('DRXP TABLE events', 'X', 'O'));"),
            [("drop", "events")],
        )
        ret_query_dyn = (
            "CREATE FUNCTION f(sql_var text) RETURNS SETOF int LANGUAGE plpgsql AS "
            "$$ BEGIN RETURN QUERY EXECUTE sql_var; END $$;"
        )
        self.assertTrue(any(kind == "unreadable" for kind, _ in self.kinds(ret_query_dyn)))
        ret_query_drop = (
            "CREATE FUNCTION f() RETURNS SETOF int LANGUAGE plpgsql AS "
            "$$ BEGIN RETURN QUERY EXECUTE format('DROP TABLE %I', 'events'); END $$;"
        )
        self.assertEqual(self.kinds(ret_query_drop), [("drop", "events")])
        if_case_drop = (
            "DO $$ BEGIN IF CASE WHEN true THEN 1 ELSE 0 END = 1 THEN "
            "ALTER TABLE t DROP COLUMN a; END IF; END $$;"
        )
        self.assertEqual(self.kinds(if_case_drop), [("drop", "a")])
        self.assertEqual(
            self.kinds("DO $$ BEGIN EXECUTE format('DROP TABLE %I', 'foo,bar'); END $$;"),
            [("drop", "foo,bar")],
        )

    def test_quoted_names_with_brackets_or_commas_do_not_hide_later_clauses(self):
        for ch in ("(", ")", ","):
            for sql, expected in (
                (
                    f'ALTER TABLE events DROP COLUMN "note{ch}", DROP COLUMN starts_at;',
                    [("drop", f"note{ch}"), ("drop", "starts_at")],
                ),
                (
                    f'DROP FUNCTION "f{ch}"(int), live_fn(int);',
                    [("drop", f"f{ch}"), ("drop", "live_fn")],
                ),
                (
                    f'ALTER TABLE events ADD COLUMN "x{ch}" int, ADD COLUMN y text NOT NULL;',
                    [("not-null", "y")],
                ),
            ):
                execute = "EXECUTE '" + sql.replace("'", "''") + "';"
                for wrapped in (
                    sql,
                    f"DO $$ BEGIN {sql} END $$;",
                    f"DO $$ BEGIN {execute} END $$;",
                ):
                    with self.subTest(sql=wrapped):
                        self.assertEqual(self.kinds(wrapped), expected)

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
                    found = self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;")
                    self.assertIn(("drop", "a"), found)
                    if value == "'x' COLLATE \"C\"":
                        self.assertEqual(found, [("drop", "a")])
                    else:
                        self.assertTrue(any(kind == "unreadable" for kind, _ in found), found)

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
                    found = self.kinds(f"DO $$ BEGIN {start} {drop} END $$;")
                    self.assertIn(("drop", "a"), found)

    def test_deeply_nested_text_is_read_once(self):
        for start, end in (("f(", ")"), ("interval ", "")):
            text = "DROP TABLE a"
            for level in range(40):
                text = f"SELECT $x{level}$x$x{level}$ || {start}$y{level}${text}$y{level}${end}"
            with self.subTest(start=start):
                self.assertEqual(self.kinds(text), [("drop", "a")])
        deep = "DROP TABLE a"
        for level in range(400):
            deep = f"SELECT $y{level}${deep}$y{level}$"
        self.assertEqual(self.kinds(deep), [("drop", "a")])

    def test_joining_strings_keeps_what_each_string_alone_shows(self):
        for text, name in (
            ("'ALTER TABLE t DROP COL' || 'UMN a'", "a"),
            ("'ALTER TABLE t DROP COLUMN '\n    || 'a'", "a"),
            ("'/* note ' || x || 'SELECT 1; ALTER TABLE t DROP COLUMN a'", "a"),
            ("'/* note ' || x || 'SELECT 1; ALTER TABLE t DROP COLUMN a; /* done */'", "a"),
            ("'UPDATE t SET b = ''' || x || '; ALTER TABLE t DROP COLUMN a'", "a"),
        ):
            with self.subTest(text=text):
                self.assertIn(("drop", name), self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;"))
        for text in (
            "coalesce(x, 'ALTER TABLE t ALTER b SET DEFAULT ''(') || '''' || (SELECT ', DROP COLUMN a')",
            "'ALTER TABLE t DROP COLUMN ' || quote_ident(c)",
            "'DROP VIEW ' || v",
            "'ALTER TABLE ' || t || ' RENAME TO x'",
        ):
            with self.subTest(unreadable=text):
                found = self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;")
                self.assertTrue(any(kind == "unreadable" for kind, _ in found), found)

    def test_concatenated_text_without_a_drop_stays_accepted(self):
        for text in (
            "'ALTER TABLE t' || ' ADD COLUMN a text'",
            "'SELECT 1 -- ' || 'ALTER TABLE t DROP COLUMN a'",
            "'-- note' || concat('ALTER TABLE t DROP COLUMN a')",
            "'ALTER TABLE t ADD COLUMN s text DEFAULT ''' || ', DROP COLUMN a' || ''''",
            "'ALTER TABLE t ADD COLUMN z text NOT NULL ' || format('DEFAULT %L', w)",
        ):
            with self.subTest(text=text):
                self.assertEqual(self.kinds(f"DO $$ BEGIN EXECUTE {text}; END $$;"), [])
        found = self.kinds(
            "DO $$ BEGIN EXECUTE 'ALTER TABLE t ADD COLUMN z int DEFAULT ' || n + 1 || ', ADD COLUMN a text'; END $$;"
        )
        self.assertTrue(any(kind == "unreadable" for kind, _ in found), found)

    def test_issue_3776_format_and_concat_drops_are_found(self):
        for sql, expected in (
            ("DO $$ BEGIN EXECUTE format('ALTER TABLE %I DROP COLUMN starts_at', 'events'); END $$;",
             [("drop", "starts_at")]),
            ("DO $$ BEGIN EXECUTE format('ALTER TABLE %I.events DROP COLUMN starts_at', 'public'); END $$;",
             [("drop", "starts_at")]),
            ("DO $$ BEGIN EXECUTE format('DROP TABLE %I', 'events'); END $$;",
             [("drop", "events")]),
            ("DO $$ BEGIN EXECUTE concat('ALTER TABLE events', ' DROP COLUMN starts_at'); END $$;",
             [("drop", "starts_at")]),
            ("DO $$ BEGIN EXECUTE format('ALTER TABLE events DROP COLUMN %I', 'starts_at'); END $$;",
             [("drop", "starts_at")]),
            ("DO $$ BEGIN EXECUTE ('ALTER TABLE events') || ' DROP COLUMN starts_at'; END $$;",
             [("drop", "starts_at")]),
            ("DO $$ BEGIN EXECUTE 'ALTER TABLE events'\n  ' DROP COLUMN starts_at'; END $$;",
             [("drop", "starts_at")]),
            ("DO $$ BEGIN EXECUTE pg_catalog.format('ALTER TABLE %1$I DROP COLUMN %2$I', 'events', 'starts_at'); END $$;",
             [("drop", "starts_at")]),
            ("DO $$ BEGIN EXECUTE format('ALTER TABLE %I DROP COLUMN starts_at', dynamic_table); END $$;",
             [("drop", "starts_at")]),
            ("DO $$ BEGIN EXECUTE format('ALTER TABLE events DROP COLUMN %I', 'default'); END $$;",
             [("drop", "default")]),
            ("DO $$ BEGIN EXECUTE concat_ws(' ', 'ALTER TABLE', 'events', 'DROP COLUMN', 'starts_at'); END $$;",
             [("drop", "starts_at")]),
            ("DO $$ BEGIN EXECUTE concat('ALTER TABLE ', quote_ident(dynamic_table), ' DROP COLUMN starts_at'); END $$;",
             [("drop", "starts_at")]),
            ("DO $$ BEGIN EXECUTE format('ALTER TYPE rank_kind RENAME VALUE %L TO %L', 'prospect', 'rookie'); END $$;",
             [("drop", "prospect")]),
            (r"DO $$ BEGIN EXECUTE E'\x41LTER TABLE events DROP COLUMN starts_at'; END $$;",
             [("drop", "starts_at")]),
            ("DO $$ DECLARE q text := format('ALTER TABLE %I DROP COLUMN starts_at', 'events'); BEGIN EXECUTE q; END $$;",
             [("drop", "starts_at")]),
        ):
            with self.subTest(sql=sql):
                self.assertEqual(self.kinds(sql), expected)

    def test_unreadable_execute_and_do_blocks_are_refused(self):
        for sql in (
            "DO $$ BEGIN EXECUTE format('ALTER TABLE events DROP COLUMN %I', col_var); END $$;",
            "DO $$ BEGIN EXECUTE format('DROP TABLE %I', tbl_var); END $$;",
            "DO $$ BEGIN EXECUTE format('ALTER TABLE %I RENAME TO new_t', tbl_var); END $$;",
            "DO $$ BEGIN EXECUTE format('ALTER TABLE %I.%I ALTER COLUMN %I TYPE timestamptz USING %I::timestamptz', "
            "c.table_schema, c.table_name, c.column_name, c.column_name); END $$;",
            "DO $$ BEGIN EXECUTE format('DROP TABLE %s', reference_name); END $$;",
            "DO $$ BEGIN EXECUTE format('SELECT 1; %s', dyn_sql); END $$;",
            "DO $$ BEGIN EXECUTE concat('ALTER TABLE events ', dyn_clause); END $$;",
            "DO $$ BEGIN EXECUTE 'ALTER TABLE events DROP COLUMN ' || col_var; END $$;",
            "DO $$ DECLARE q text; BEGIN q := 'ALTER TABLE events'; q := q || ' DROP COLUMN starts_at'; EXECUTE q; END $$;",
            "DO $$ BEGIN EXECUTE format('%I TABLE events', op); END $$;",
            "DO $$ BEGIN EXECUTE format('ALTER TABLE events %I COLUMN starts_at', op); END $$;",
            "DO $$ BEGIN EXECUTE format('ALTER TABLE events ALTER COLUMN starts_at %I NOT NULL', op); END $$;",
            "DO $$ BEGIN EXECUTE format('SELECT ''%I''', x); END $$;",
            "DO $$ BEGIN EXECUTE format('-- %I', x); END $$;",
            "DO $$ BEGIN EXECUTE format('DO %L', dyn_body); END $$;",
            "DO $$ BEGIN EXECUTE format('ALTER TYPE rank_kind RENAME VALUE %L TO ''x''', old_v); END $$;",
            "DO LANGUAGE plpython3u $$ plpy.execute('DROP TABLE events') $$;",
            "DO $$ DECLARE v text := 'SELECT 1'; BEGIN \"v\" := 'ALTER TABLE events'; EXECUTE v; END $$;",
            "DO $$ <<blk>> DECLARE v text := 'SELECT 1'; BEGIN blk.v := 'ALTER TABLE events'; EXECUTE v; END blk; $$;",
            "DO $$ <<\"blk\">> DECLARE \"v\" text := 'SELECT 1'; BEGIN \"blk\".\"v\" := 'ALTER TABLE events'; EXECUTE \"v\"; END \"blk\"; $$;",
            "DO $$ DECLARE v text := 'SELECT 1'; BEGIN SELECT 'ALTER TABLE events' INTO \"v\"; EXECUTE v; END $$;",
            "DO $$ DECLARE c refcursor; BEGIN OPEN c FOR EXECUTE dyn_sql; END $$;",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpython3u AS $$ plpy.execute('DROP TABLE events') $$;",
        ):
            with self.subTest(sql=sql):
                found = self.kinds(sql)
                self.assertTrue(any(kind == "unreadable" for kind, _ in found), found)

    def test_drops_in_function_procedure_trigger_and_call_arguments_are_found(self):
        for sql, expected in (
            (
                "CREATE FUNCTION retire_starts_at() RETURNS void LANGUAGE plpgsql AS $$\n"
                "BEGIN\n  ALTER TABLE events DROP COLUMN starts_at;\nEND $$;\n"
                "SELECT retire_starts_at();\nDROP FUNCTION retire_starts_at();",
                [("drop", "starts_at"), ("drop", "retire_starts_at")],
            ),
            (
                "CREATE PROCEDURE retire_starts_at() LANGUAGE plpgsql AS $$\n"
                "BEGIN\n  ALTER TABLE events DROP COLUMN starts_at;\nEND $$;\n"
                "CALL retire_starts_at();",
                [("drop", "starts_at")],
            ),
            (
                "CREATE FUNCTION trig_retire() RETURNS trigger LANGUAGE plpgsql AS $$\n"
                "BEGIN\n  ALTER TABLE events DROP COLUMN starts_at;\n  RETURN NEW;\nEND $$;\n"
                "CREATE TRIGGER trg AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION trig_retire();",
                [("drop", "starts_at")],
            ),
            (
                "CREATE FUNCTION retire_starts_at() RETURNS void LANGUAGE sql AS $$\n"
                "  ALTER TABLE events DROP COLUMN starts_at;\n$$;\nSELECT retire_starts_at();",
                [("drop", "starts_at")],
            ),
            (
                "CREATE FUNCTION retire_starts_at() RETURNS void LANGUAGE sql\n"
                "BEGIN ATOMIC\n  ALTER TABLE events DROP COLUMN starts_at;\nEND;",
                [("drop", "starts_at")],
            ),
            (
                "CREATE FUNCTION retire_starts_at() RETURNS void LANGUAGE plpgsql AS $$\n"
                "BEGIN\n  EXECUTE format('ALTER TABLE %I DROP COLUMN starts_at', 'events');\nEND $$;",
                [("drop", "starts_at")],
            ),
            (
                "SELECT pg_temp.run('ALTER TABLE events DROP COLUMN starts_at');",
                [("drop", "starts_at")],
            ),
            (
                "SELECT pg_temp.run(format('ALTER TABLE %I DROP COLUMN starts_at', 'events'));",
                [("drop", "starts_at")],
            ),
            (
                "SELECT pg_temp.run(concat('ALTER TABLE events', ' DROP COLUMN starts_at'));",
                [("drop", "starts_at")],
            ),
            (
                "SELECT pg_temp.run(('ALTER TABLE events') || ' DROP COLUMN starts_at');",
                [("drop", "starts_at")],
            ),
            (
                "DO $$ DECLARE v text := 'ALTER TABLE events DROP COLUMN starts_at'; BEGIN PERFORM pg_temp.run(v); END $$;",
                [("drop", "starts_at")],
            ),
            (
                "DO $$ BEGIN IF pg_temp.run('ALTER TABLE events DROP COLUMN starts_at') THEN NULL; END IF; END $$;",
                [("drop", "starts_at")],
            ),
        ):
            with self.subTest(sql=sql):
                self.assertEqual(self.kinds(sql), expected)

    def test_review_corpus_refuses_live_drops(self):
        from test_migration_rollback_differential import destructive_sql, refused

        for sql in dict.fromkeys(destructive_sql()):
            with self.subTest(sql=sql):
                self.assertTrue(refused(self.kinds(sql)))

    def test_unreadable_nested_blocks_fail_closed(self):
        for sql in (
            "SELECT run('DO LANGUAGE other $x$ BEGIN NULL; END $x$');",
            "SELECT mk('BEGIN PERFORM 1;');",
            "SELECT mk('CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS unknown_body');",
            r"CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS U&'BEGIN ALTER TABLE t DROP COLUMN a\0062; END';",
        ):
            with self.subTest(sql=sql):
                self.assertIn("unreadable", [kind for kind, _ in self.kinds(sql)])

    def test_quoted_languages_and_execute_arguments(self):
        drop = "ALTER TABLE events DROP COLUMN starts_at"
        helper = f"pg_temp.run('{drop}')"
        for sql in (
            f'CREATE FUNCTION retire() RETURNS void LANGUAGE "plpgsql" AS $$ BEGIN {drop}; END $$;',
            f'CREATE PROCEDURE retire() AS $$ BEGIN {drop}; END $$ LANGUAGE "plpgsql";',
            f'CREATE FUNCTION retire() RETURNS trigger LANGUAGE "plpgsql" AS $$ BEGIN {drop}; RETURN NEW; END $$;',
            f"""CREATE FUNCTION language() RETURNS void LANGUAGE "plpgsql" AS'BEGIN {drop}; END';""",
            f"ALTER TABLE other ADD COLUMN z int DEFAULT {helper};",
            "DO $$ BEGIN EXECUTE 'SELECT $1' USING pg_temp.run(format('ALTER TABLE %I DROP COLUMN starts_at', 'events')); END $$;",
            f"DO $$ BEGIN EXECUTE 'SELECT $1' USING {helper}; END $$;",
            f"DO $$ DECLARE n int; BEGIN EXECUTE 'SELECT $2' INTO n USING 1, {helper}; END $$;",
            f"DO $$ DECLARE c refcursor; BEGIN OPEN c FOR EXECUTE 'SELECT $1' USING {helper}; END $$;",
            f"DO $$ DECLARE r record; BEGIN FOR r IN EXECUTE 'SELECT $1' USING {helper} LOOP NULL; END LOOP; END $$;",
        ):
            with self.subTest(sql=sql):
                self.assertEqual(self.kinds(sql), [("drop", "starts_at")])

    def test_routine_and_case_expressions(self):
        helper = "pg_temp.run('ALTER TABLE events DROP COLUMN starts_at')"
        for sql in (
            "CREATE FUNCTION retire() RETURNS void LANGUAGE sql AS 'ALTER TABLE events DROP COL'\n 'UMN starts_at';",
            f"CREATE PROCEDURE retire(n int DEFAULT {helper}) LANGUAGE plpgsql AS $$ BEGIN NULL; END $$;",
            f"CREATE FUNCTION retire(n int = {helper}) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT n; END;",
            f"DO $$ DECLARE c refcursor; BEGIN OPEN c FOR EXECUTE CASE {helper} "
            "WHEN 1 THEN 'SELECT 1' ELSE 'SELECT 2' END; END $$;",
        ):
            with self.subTest(sql=sql):
                self.assertEqual(self.kinds(sql), [("drop", "starts_at")])

        for sql in (
            "CREATE FUNCTION ok(n int DEFAULT length('safe')) RETURNS int LANGUAGE sql AS 'SELECT '\n 'n';",
            "DO $$ BEGIN CASE length('safe') WHEN 4 THEN NULL; END CASE; END $$;",
            "DO $$ BEGIN EXECUTE CASE WHEN length('safe') = 4 THEN 'SELECT 1' ELSE 'SELECT 2' END; END $$;",
        ):
            with self.subTest(sql=sql):
                self.assertEqual(self.kinds(sql), [])

    def test_harmless_format_and_concat_uses_stay_accepted(self):
        for sql in (
            "DO $$ BEGIN EXECUTE format('ALTER TABLE %I.events ALTER COLUMN recorded_at DROP DEFAULT', c.table_schema); END $$;",
            "DO $$ BEGIN EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE %I.%I TO two_bot_runtime', schema_name, table_name); END $$;",
            "DO $$ BEGIN EXECUTE pg_catalog.format('SELECT COALESCE(max(version), 0) FROM %I.guild_settings', target_schema) INTO stored_max; END $$;",
            "DO $$ BEGIN EXECUTE format('ALTER TABLE %I.events ADD COLUMN extra text', current_schema()); END $$;",
            "DO $$ BEGIN EXECUTE format('ALTER TABLE %I.events ALTER COLUMN %I DROP DEFAULT', s, c); END $$;",
            "DO $$ BEGIN EXECUTE format('ALTER TABLE events ADD COLUMN extra text DEFAULT %L', dyn_val); END $$;",
            "DO $$ BEGIN EXECUTE format('ALTER TABLE events RENAME CONSTRAINT %I TO %I', old_c, new_c); END $$;",
            "DO $$ BEGIN EXECUTE format('ALTER TABLE events ATTACH PARTITION %I FOR VALUES IN (1)', part_t); END $$;",
            "DO $$ BEGIN EXECUTE concat('ALTER TABLE events', ' ADD COLUMN extra text'); END $$;",
            "DO $$ BEGIN EXECUTE concat('GRANT SELECT ON ', quote_ident(s), '.events TO app'); END $$;",
            "DO $$ BEGIN EXECUTE concat_ws(' ', 'ALTER TABLE', 'events', 'ADD COLUMN extra text'); END $$;",
            "DO $$ BEGIN EXECUTE 'ALTER TABLE events'\n  ' ADD COLUMN extra text'; END $$;",
            "DO $$ DECLARE q text := format('GRANT SELECT ON TABLE %I.events TO app', current_schema()); BEGIN EXECUTE q; END $$;",
            "CREATE FUNCTION harmless() RETURNS void LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'Do not modify rows'; END $$;",
            "COMMENT ON COLUMN events.starts_at IS 'Do not drop';",
        ):
            with self.subTest(sql=sql):
                self.assertEqual(self.kinds(sql), [])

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
        ):
            with self.subTest(text=text):
                sql = f"DO $$ BEGIN EXECUTE {text}; END $$;\n"
                self.assertEqual(self.check(sql), 1)
                self.assertEqual(self.check(f"-- rollback-safe-drop: live_col\n{sql}"), 0)
        for text in (
            "'ALTER TABLE things ADD COLUMN z int DEFAULT ' || n + 1 || ', DROP COLUMN live_col'",
            "'ALTER TABLE things ADD COLUMN z text DEFAULT ' || now() - interval '1 day' || ', DROP COLUMN live_col'",
        ):
            with self.subTest(unreadable=text):
                sql = f"DO $$ BEGIN EXECUTE {text}; END $$;\n"
                self.assertEqual(self.check(sql), 1)

    def test_issue_3776_format_and_concat_live_drops_fail_and_unused_pass(self):
        for sql, live_name, dead_sql in (
            (
                "DO $$ BEGIN EXECUTE format('ALTER TABLE %I DROP COLUMN live_col', 'things'); END $$;\n",
                "live_col",
                "DO $$ BEGIN EXECUTE format('ALTER TABLE %I DROP COLUMN dead_col', 'things'); END $$;\n",
            ),
            (
                "DO $$ BEGIN EXECUTE format('ALTER TABLE %I.things DROP COLUMN live_col', 'public'); END $$;\n",
                "live_col",
                "DO $$ BEGIN EXECUTE format('ALTER TABLE %I.things DROP COLUMN dead_col', 'public'); END $$;\n",
            ),
            (
                "DO $$ BEGIN EXECUTE format('DROP TABLE %I', 'things'); END $$;\n",
                "things",
                "DO $$ BEGIN EXECUTE format('DROP TABLE %I', 'dead_things'); END $$;\n",
            ),
            (
                "DO $$ BEGIN EXECUTE concat('ALTER TABLE things', ' DROP COLUMN live_col'); END $$;\n",
                "live_col",
                "DO $$ BEGIN EXECUTE concat('ALTER TABLE things', ' DROP COLUMN dead_col'); END $$;\n",
            ),
            (
                "DO $$ BEGIN EXECUTE format('ALTER TABLE things DROP COLUMN %I', 'live_col'); END $$;\n",
                "live_col",
                "DO $$ BEGIN EXECUTE format('ALTER TABLE things DROP COLUMN %I', 'dead_col'); END $$;\n",
            ),
            (
                "DO $$ BEGIN EXECUTE ('ALTER TABLE things') || ' DROP COLUMN live_col'; END $$;\n",
                "live_col",
                "DO $$ BEGIN EXECUTE ('ALTER TABLE things') || ' DROP COLUMN dead_col'; END $$;\n",
            ),
            (
                "DO $$ BEGIN EXECUTE 'ALTER TABLE things'\n  ' DROP COLUMN live_col'; END $$;\n",
                "live_col",
                "DO $$ BEGIN EXECUTE 'ALTER TABLE things'\n  ' DROP COLUMN dead_col'; END $$;\n",
            ),
            (
                "DO $$ DECLARE q text := format('ALTER TABLE %I DROP COLUMN live_col', 'things'); BEGIN EXECUTE q; END $$;\n",
                "live_col",
                "DO $$ DECLARE q text := format('ALTER TABLE %I DROP COLUMN dead_col', 'things'); BEGIN EXECUTE q; END $$;\n",
            ),
        ):
            with self.subTest(sql=sql):
                self.assertEqual(self.check(sql), 1)
                self.assertEqual(self.check(f"-- rollback-safe-drop: {live_name}\n{sql}"), 0)
                self.assertEqual(self.check(dead_sql), 0)

    def test_drops_in_functions_procedures_triggers_and_calls_fail(self):
        for sql in (
            "CREATE FUNCTION retire_live() RETURNS void LANGUAGE plpgsql AS $$\n"
            "BEGIN\n  ALTER TABLE things DROP COLUMN live_col;\nEND $$;\n"
            "SELECT retire_live();\nDROP FUNCTION retire_live();\n",
            "CREATE PROCEDURE retire_live() LANGUAGE plpgsql AS $$\n"
            "BEGIN\n  ALTER TABLE things DROP COLUMN live_col;\nEND $$;\n"
            "CALL retire_live();\n",
            "CREATE FUNCTION trig_live() RETURNS trigger LANGUAGE plpgsql AS $$\n"
            "BEGIN\n  ALTER TABLE things DROP COLUMN live_col;\n  RETURN NEW;\nEND $$;\n",
            "CREATE FUNCTION retire_live() RETURNS void LANGUAGE sql AS $$\n"
            "  ALTER TABLE things DROP COLUMN live_col;\n$$;\n",
            "CREATE FUNCTION retire_live() RETURNS void LANGUAGE sql\n"
            "BEGIN ATOMIC\n  ALTER TABLE things DROP COLUMN live_col;\nEND;\n",
            "CREATE FUNCTION retire() RETURNS void LANGUAGE sql AS 'SELECT 1;'\n"
            " 'ALTER TABLE members DROP COLUMN live_col';\n"
            "SELECT retire();\n",
            "CREATE FUNCTION retire(n int DEFAULT pg_temp.run('ALTER TABLE members DROP COLUMN live_col'))\n"
            "RETURNS int LANGUAGE sql AS $$ SELECT n $$;\n"
            "SELECT retire();\n",
            "DO $$ BEGIN CASE pg_temp.run('ALTER TABLE members DROP COLUMN live_col')\n"
            "WHEN 1 THEN NULL; END CASE; END $$;\n",
            "DO $$ BEGIN EXECUTE CASE WHEN pg_temp.run('ALTER TABLE members DROP COLUMN live_col') = 1 THEN 'SELECT 1' ELSE 'SELECT 2' END; END $$;\n",
            "SELECT pg_temp.run('ALTER TABLE things DROP COLUMN live_col');\n",
        ):
            with self.subTest(sql=sql):
                self.assertEqual(self.check(sql), 1)
                self.assertEqual(self.check(f"-- rollback-safe-drop: live_col\n{sql}"), 0)

    def test_unreadable_execute_fails_even_for_unused_names_and_harmless_passes(self):
        for sql in (
            "DO $$ BEGIN EXECUTE format('ALTER TABLE things DROP COLUMN %I', col_var); END $$;\n",
            "DO $$ BEGIN EXECUTE format('DROP TABLE %I', tbl_var); END $$;\n",
            "DO $$ DECLARE q text; BEGIN q := 'ALTER TABLE things'; q := q || ' DROP COLUMN live_col'; EXECUTE q; END $$;\n",
            "DO $$ BEGIN EXECUTE 'ALTER TABLE things DROP COLUMN ' || col_var; END $$;\n",
        ):
            with self.subTest(refused=sql):
                self.assertEqual(self.check(sql), 1)
        for sql in (
            "DO $$ BEGIN EXECUTE format('ALTER TABLE %I.things ALTER COLUMN live_col DROP DEFAULT', c.table_schema); END $$;\n",
            "DO $$ BEGIN EXECUTE concat('ALTER TABLE things', ' ADD COLUMN extra text'); END $$;\n",
        ):
            with self.subTest(accepted=sql):
                self.assertEqual(self.check(sql), 0)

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
