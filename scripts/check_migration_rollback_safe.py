#!/usr/bin/env python3
"""Fail a PR whose new migration is not rollback-safe (expand/contract).

Every merge to main deploys production, and its migrations apply first, so
the release still serving must keep working on the new schema. For each
migration file ADDED since --base this refuses:

* DROP TABLE, DROP [COLUMN], RENAME COLUMN, RENAME TO (a table rename),
  ALTER COLUMN ... TYPE and ALTER COLUMN ... SET NOT NULL of a name the base
  source (what is live) still uses outside the migration files;
* ADD COLUMN ... NOT NULL without a DEFAULT (old code cannot fill it).

A name the base source no longer mentions was released unused, so dropping
it is the contract step. Generic names that other code legitimately uses can
be acknowledged in the migration with `-- rollback-safe-drop: <name>`.

Only this repository's source is searched: a column that two-web-next still
reads needs the same expand/contract care, which this check cannot see.
"""

import argparse
import re
import subprocess
import sys

MIGRATION_DIRS = ("crates/cutover/migrations", "crates/store/migrations")
SOURCE_PATHS = ("crates", "wrangler/src")
ZERO = "0" * 40

IDENT = r'(?:"[^"]+"|[A-Za-z_][A-Za-z0-9_$]*)'
QUALIFIED = rf"{IDENT}(?:\s*\.\s*{IDENT})*"
DROP_TABLE = re.compile(rf"\bDROP\s+TABLE\s+(?:IF\s+EXISTS\s+)?({QUALIFIED}(?:\s*,\s*{QUALIFIED})*)", re.I)
ALTER_TABLE = re.compile(rf"\bALTER\s+TABLE\s+(?:IF\s+EXISTS\s+)?(?:ONLY\s+)?({QUALIFIED})\s+(.*)", re.I | re.S)
DROP_COLUMN = re.compile(
    rf"\bDROP\s+(?:COLUMN\s+)?(?:IF\s+EXISTS\s+)?(?!(?:CONSTRAINT|DEFAULT|NOT|IDENTITY|EXPRESSION)\b)({IDENT})", re.I)
TIGHTEN_COLUMN = re.compile(rf"\bALTER\s+(?:COLUMN\s+)?({IDENT})\s+(?:SET\s+DATA\s+TYPE|TYPE|SET\s+NOT\s+NULL)\b", re.I)
RENAME_COLUMN = re.compile(rf"\bRENAME\s+(?:COLUMN\s+)?({IDENT})\s+TO\s+{IDENT}", re.I)
RENAME_TABLE = re.compile(r"^\s*RENAME\s+TO\b", re.I)
ADD_COLUMN = re.compile(rf"\bADD\s+(?:COLUMN\s+)?(?:IF\s+NOT\s+EXISTS\s+)?({IDENT})\s+(.*)", re.I | re.S)
ACK = re.compile(r"--\s*rollback-safe-drop:\s*([A-Za-z0-9_\"$.]+)", re.I)


def git(*args, check=True):
    return subprocess.run(["git", *args], capture_output=True, text=True, check=check).stdout


def strip_comments(sql):
    sql = re.sub(r"/\*.*?\*/", " ", sql, flags=re.S)
    return re.sub(r"--[^\n]*", " ", sql)


def bare(name):
    return name.split(".")[-1].strip().strip('"').lower()


def split_clauses(body):
    """Split an ALTER TABLE body on commas outside parentheses."""
    clauses, depth, current = [], 0, []
    for char in body:
        depth += char == "("
        depth -= char == ")"
        if char == "," and depth == 0:
            clauses.append("".join(current))
            current = []
        else:
            current.append(char)
    clauses.append("".join(current))
    return clauses


def findings(sql):
    """Return (kind, name) pairs: kind is 'drop' (check usage) or 'not-null'."""
    found = []
    for statement in strip_comments(sql).split(";"):
        for match in DROP_TABLE.finditer(statement):
            found += [("drop", bare(n)) for n in re.split(r"\s*,\s*", match.group(1).strip())]
        alter = ALTER_TABLE.search(statement)
        if not alter:
            continue
        table = bare(alter.group(1))
        for clause in split_clauses(alter.group(2)):
            if RENAME_TABLE.match(clause):
                found.append(("drop", table))
            for pattern in (DROP_COLUMN, RENAME_COLUMN, TIGHTEN_COLUMN):
                column = pattern.search(clause)
                if column:
                    found.append(("drop", bare(column.group(1))))
            add = ADD_COLUMN.search(clause)
            if add and not re.match(r"\s*(?:CONSTRAINT|PRIMARY|UNIQUE|FOREIGN|CHECK)\b", clause.split("ADD", 1)[-1], re.I):
                rest = add.group(2)
                serial = re.match(r"\s*(?:BIG|SMALL)?SERIAL\b", rest, re.I)
                if re.search(r"\bNOT\s+NULL\b", rest, re.I) and not serial and not re.search(
                        r"\b(?:DEFAULT|GENERATED|IDENTITY)\b", rest, re.I):
                    found.append(("not-null", bare(add.group(1))))
    return found


def used_in_base(base, name):
    """Does the base source mention the name outside the migration files?"""
    out = subprocess.run(
        ["git", "grep", "-l", "-i", "-w", "-F", "-e", name, base, "--", *SOURCE_PATHS,
         *(f":(exclude){d}" for d in MIGRATION_DIRS)],
        capture_output=True, text=True,
    )
    return bool(out.stdout.strip())


def added_migrations(base):
    names = git("diff", "--name-only", "--diff-filter=A", f"{base}...HEAD", "--", *MIGRATION_DIRS)
    return [n for n in names.splitlines() if n.endswith(".sql")]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", default="", help="base commit (the live release)")
    args = parser.parse_args(argv)
    base = args.base.strip()
    if not base or base == ZERO or git("cat-file", "-t", base, check=False).strip() != "commit":
        print("no base commit to compare with; nothing to check")
        return 0
    problems = []
    for path in added_migrations(base):
        with open(path, encoding="utf-8") as handle:
            sql = handle.read()
        acknowledged = {bare(m) for m in ACK.findall(sql)}
        for kind, name in findings(sql):
            if kind == "not-null":
                problems.append(f"{path}: new NOT NULL column {name!r} has no DEFAULT; "
                                "add it nullable or with a default, backfill, then tighten in a later release")
            elif name not in acknowledged and used_in_base(base, name):
                problems.append(f"{path}: drops, renames or tightens {name!r}, which the live release still uses; "
                                "release the code change first, then drop it in a later release "
                                "(or add `-- rollback-safe-drop: " + name + "` if the name only matches unrelated code)")
    for problem in problems:
        print(f"::error::{problem}")
    if problems:
        print("Migrations must stay compatible with the release that is live while they apply.")
        return 1
    print("added migrations are rollback-safe")
    return 0


if __name__ == "__main__":
    sys.exit(main())
