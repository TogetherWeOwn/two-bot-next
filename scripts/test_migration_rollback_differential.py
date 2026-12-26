"""Compare the rollback checker with the reviewed parent and audit shipped migrations.

Run without arguments for the current checker. Pass the parent and previous checker
files from the repository root to compare revisions and audit shipped migrations.
"""

from pathlib import Path
import runpy
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_migration_rollback_safe as current  # noqa: E402


DROP = "ALTER TABLE events DROP COLUMN starts_at"


def literals(text):
    escaped = text.replace("'", "''")
    for prefix in ("", "E", "U&"):
        yield f"{prefix}'{escaped}'"
    tag = "$outer$" if "$arg$" in text else "$arg$"
    yield tag + text + tag


def destructive_sql():
    yield DROP
    yield "DROP TABLE events"
    yield "ALTER TABLE events ALTER COLUMN starts_at TYPE text"
    for expr in (
        "format('ALTER TABLE %I DROP COLUMN starts_at', 'events')",
        "format('ALTER TABLE %I.events DROP COLUMN starts_at', 'public')",
        "format('DROP TABLE %I', 'events')",
        "concat('ALTER TABLE events', ' DROP COLUMN starts_at')",
        "format('ALTER TABLE events DROP COLUMN %I', 'starts_at')",
        "('ALTER TABLE events') || ' DROP COLUMN starts_at'",
        "'ALTER TABLE events'\n ' DROP COLUMN starts_at'",
        "'ALTER TABLE events ADD COLUMN z int DEFAULT ' || n + 1 || ', DROP COLUMN starts_at'",
    ):
        yield f"DO $$ BEGIN EXECUTE {expr}; END $$;"
        yield f"SELECT run({expr}) FROM (VALUES (3)) t(n);"
    for name in ("current_setting('my.table')", "quote_ident(t)"):
        arg = f"'ALTER TABLE ' || {name} || ' DROP COLUMN starts_at'"
        yield f"SELECT run({arg});"
        yield f"DO $$ BEGIN EXECUTE format('SELECT %L', run({arg})); END $$;"
        yield f"SELECT mk('BEGIN ALTER TABLE ' || {name} || ' DROP COLUMN starts_at; END');"
    yield f"SELECT run('BEGIN TRANSACTION; {DROP}; COMMIT');"
    for target in ('"v"', 'blk.v', '"blk"."v"'):
        yield f"""DO $$ <<blk>> DECLARE v text := 'SELECT 1'; BEGIN {target} := '{DROP}'; EXECUTE v; END $$;"""
    yield f"CREATE FUNCTION f() RETURNS void LANGUAGE sql AS 'SELECT 1;'\n '{DROP}'; SELECT f();"
    yield f"CREATE FUNCTION f() RETURNS void LANGUAGE sql BEGIN ATOMIC {DROP}; END;"
    yield f"CREATE FUNCTION f() RETURNS void LANGUAGE sql AS $$ {DROP}; $$; SELECT f();"
    yield f"CREATE FUNCTION language() RETURNS void LANGUAGE plpgsql AS'BEGIN {DROP}; END';"
    yield f"CREATE PROCEDURE p(n int DEFAULT run('{DROP}')) LANGUAGE plpgsql AS $$ BEGIN NULL; END $$;"
    yield f"DO $$ BEGIN EXECUTE 'SELECT $1' USING run('{DROP}'); END $$;"
    yield f"DO $$ BEGIN IF run('{DROP}') = 1 THEN NULL; END IF; END $$;"
    yield f"SELECT mk('DECLARE n int; BEGIN {DROP}; END');"
    yield f"SELECT mk('<<blk>> BEGIN {DROP}; END blk');"
    for lang in ("plpgsql", '"plpgsql"', "'plpgsql'"):
        for body in literals(f"BEGIN {DROP}; END"):
            for header in ("FUNCTION f() RETURNS void", "PROCEDURE p()", "FUNCTION f() RETURNS trigger"):
                yield f"CREATE {header} LANGUAGE {lang} AS {body};"
                yield f"CREATE {header} AS {body} LANGUAGE {lang};"
            yield f"SELECT mk({body});"
            yield f"DO LANGUAGE {lang} {body};"
            for nested in literals(f"DO LANGUAGE {lang} {body}"):
                yield f"SELECT run({nested});"
    for literal in literals(DROP):
        helper = f"pg_temp.run({literal})"
        yield f"SELECT {helper};"
        yield f"CREATE FUNCTION f(n int DEFAULT {helper}) RETURNS int LANGUAGE sql AS $$ SELECT n $$;"
        yield f"ALTER TABLE other ADD COLUMN z int DEFAULT {helper};"
        yield f"DO $$ BEGIN CASE {helper} WHEN 1 THEN NULL; END CASE; END $$;"
        for expr in (
            f"'SELECT 1 -- ' || quote_literal({helper})",
            f"'SELECT 1 -- ' || concat(quote_literal({helper}))",
            f"format('SELECT %L', {helper})",
            f"format('SELECT 1 AS %I', {helper})",
            f"format('SELECT 1', {helper})",
            f"format('SELECT %1$s', 1, {helper})",
            f"'SELECT ' || quote_literal({helper})",
            f"CASE WHEN {helper} = 1 THEN 'SELECT 1' ELSE 'SELECT 2' END",
            f"'SELECT $1' USING {helper}",
        ):
            yield f"DO $$ BEGIN EXECUTE {expr}; END $$;"
            yield f"DO $$ DECLARE c refcursor; BEGIN OPEN c FOR EXECUTE {expr}; END $$;"
            yield f"DO $$ DECLARE r record; BEGIN FOR r IN EXECUTE {expr} LOOP NULL; END LOOP; END $$;"
            yield f'CREATE FUNCTION f() RETURNS void LANGUAGE "plpgsql" AS $$ BEGIN EXECUTE {expr}; END $$;'


def refused(results):
    return any(kind == "unreadable" or name in ("starts_at", "events") for kind, name in results)


def check_corpus(cases, caught):
    for sql in sorted(set(cases) - caught):
        print("Missed:", sql)
    safe = (
        "SELECT run('BEGIN TRANSACTION; SELECT 1; COMMIT');",
        "SELECT run('BEGIN WORK; SELECT 1; COMMIT');",
        "DO $$ BEGIN EXECUTE 'SELECT 1 -- ' || 'ALTER TABLE events DROP COLUMN starts_at'; END $$;",
        "DO $$ BEGIN EXECUTE '-- note' || concat('ALTER TABLE events DROP COLUMN starts_at'); END $$;",
        "DO $$ BEGIN EXECUTE 'ALTER TABLE events ADD COLUMN z text NOT NULL ' || format('DEFAULT %L', w); END $$;",
        "COMMENT ON COLUMN events.starts_at IS 'Do not drop';",
        "SELECT mk('BEGIN NULL; END');",
        "SELECT run('ALTER TABLE events ADD COLUMN z int');",
        "DO $$ BEGIN EXECUTE format('ALTER TABLE %I ADD COLUMN z int', 'events'); END $$;",
        "DO $$ BEGIN EXECUTE format('SELECT %L', lower('safe')); END $$;",
        "DO $$ BEGIN EXECUTE format('ALTER TABLE events RENAME CONSTRAINT %I TO z', n); END $$;",
        "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS U&'BEGIN NULL; END';",
        """SELECT run('DO LANGUAGE "plpgsql" $x$ BEGIN NULL; END $x$');""",
    )
    alarms = [sql for sql in safe if current.findings(sql)]
    print(f"{len(safe)} safe cases, false alarms {alarms}")
    return int(bool(alarms) or len(caught) != len(cases))


def compare(cases, head, base_path, previous_path):
    base = runpy.run_path(base_path)["findings"]
    previous = runpy.run_path(previous_path)["findings"]
    parent = {sql for sql in cases if refused(base(sql))}
    reviewed = {sql for sql in cases if refused(previous(sql))}
    print(f"{len(cases)} cases, base/previous/head refusals {[len(parent), len(reviewed), len(head)]}")
    print(f"{len(parent - head)} base losses, {len(reviewed - head)} previous losses")
    paths = sorted(Path("crates").glob("*/migrations/*.sql"))
    print(f"Auditing {len(paths)} shipped migrations")
    for path in paths:
        sql = path.read_text()
        old, prior, now = (set(check(sql)) for check in (base, previous, current.findings))
        if old != now or prior != now:
            print(path.name, "added vs base", sorted(now - old), "removed", sorted(old - now),
                  "added vs previous", sorted(now - prior), "removed", sorted(prior - now))


if __name__ == "__main__":
    cases = list(dict.fromkeys(destructive_sql()))
    head = {sql for sql in cases if refused(current.findings(sql))}
    if sys.argv[1:]:
        compare(cases, head, *sys.argv[1:])
    sys.exit(check_corpus(cases, head))
