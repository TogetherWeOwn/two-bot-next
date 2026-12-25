#!/usr/bin/env python3
"""Fail a PR or commit whose new/changed migration breaks the live release (expand/contract).

Every merge to main deploys production, and its migrations apply first, so
the release still serving must keep working on the new schema. For each
new or changed migration file since --base this refuses:

* DROP TABLE, DROP [MATERIALIZED] VIEW, DROP FUNCTION, DROP TYPE,
  DROP [COLUMN], RENAME COLUMN/TABLE/VIEW/FUNCTION/TYPE/ENUM VALUE,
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
from pathlib import Path
import re
import subprocess
import sys

MIGRATION_DIRS = ("crates/cutover/migrations", "crates/store/migrations")
SOURCE_PATHS = ("crates", "wrangler/src", "sql")
ZERO = "0" * 40
GIT_TIMEOUT_SECONDS = 30

IDENT = r'(?:"[^"]+"|[A-Za-z_][A-Za-z0-9_$]*)'
QUALIFIED = rf"{IDENT}(?:\s*\.\s*{IDENT})*"
LITERAL = (
    r"(?<![\w$])[eE]'(?:[^'\\]|\\.|'')*'"
    r"|'[^']*(?:''[^']*)*'"
    r'|"[^"]*(?:""[^"]*)*"'
    r"|(?<![\w$])(\$(?:[A-Za-z_]\w*)?\$).*?\1"
)
LITERAL_RE = re.compile(LITERAL, re.S)
LITERAL_OR_COMMENT_RE = re.compile(LITERAL + r"|--[^\n]*|/\*", re.S)
LITERAL_OR_ALTER_RE = re.compile(LITERAL + r"|;|\b(?i:ALTER\s+TABLE)\b", re.S)
CAST = rf"(?:\s*::\s*[\w.]+(?:\s*\([\d\s,]*\)|\s*\[\d*\])*|\s*\b(?i:COLLATE)\s+{QUALIFIED})*"
CAST_RE = re.compile(CAST)
CONCAT_RE = re.compile(CAST + r"\s*\|\|\s*")
VALUE_TOKEN_RE = re.compile(LITERAL + r"|\s*[(\[]|[\w$.]+|\|\||.", re.S)
VALUE_ENDS = frozenset((",", ")", "]", "||", "USING", "INTO", "THEN", "LOOP", "WHEN", "ELSE", "END"))
UNKNOWN_PART = "\nunresolved\n"
DROP_TABLE = re.compile(rf"\bDROP\s+TABLE\s+(?:IF\s+EXISTS\s+)?({QUALIFIED}(?:\s*,\s*{QUALIFIED})*)", re.I)
DROP_VIEW = re.compile(
    rf"\bDROP\s+(?:MATERIALIZED\s+)?VIEW\s+(?:IF\s+EXISTS\s+)?({QUALIFIED}(?:\s*,\s*{QUALIFIED})*)", re.I
)
DROP_FUNCTION = re.compile(
    rf"\bDROP\s+(?:FUNCTION|PROCEDURE)\s+(?:IF\s+EXISTS\s+)?(.*)", re.I | re.S
)
FUNC_ITEM = re.compile(rf"^\s*({QUALIFIED})(?=\s|\(|$|;)", re.I)
DROP_TYPE = re.compile(
    rf"\bDROP\s+TYPE\s+(?:IF\s+EXISTS\s+)?({QUALIFIED}(?:\s*,\s*{QUALIFIED})*)", re.I
)
ALTER_TABLE = re.compile(rf"\bALTER\s+TABLE\s+(?:IF\s+EXISTS\s+)?(?:ONLY\s+)?({QUALIFIED})\s+(.*)", re.I | re.S)
ALTER_VIEW_RENAME = re.compile(
    rf"\bALTER\s+(?:MATERIALIZED\s+)?VIEW\s+(?:IF\s+EXISTS\s+)?({QUALIFIED})\s+RENAME\s+(?:(COLUMN\s+)?({IDENT})\s+TO\b|TO\b)",
    re.I,
)
ALTER_FUNCTION_RENAME = re.compile(
    rf"\bALTER\s+(?:FUNCTION|PROCEDURE)\s+({QUALIFIED})(?:\s*\([^)]*\))?\s+RENAME\s+TO\b", re.I
)
ALTER_TYPE_RENAME = re.compile(
    rf"\bALTER\s+TYPE\s+({QUALIFIED})\s+RENAME\s+(?:VALUE\s+'([^']+)'\s+TO\b|TO\b)", re.I
)
DROP_COLUMN = re.compile(
    rf"\bDROP\s+(?:COLUMN\s+)?(?:IF\s+EXISTS\s+)?(?!(?:CONSTRAINT|DEFAULT|NOT|IDENTITY|EXPRESSION)\b)({IDENT})", re.I)
TIGHTEN_COLUMN = re.compile(rf"\bALTER\s+(?:COLUMN\s+)?({IDENT})\s+(?:SET\s+DATA\s+TYPE|TYPE|SET\s+NOT\s+NULL)\b", re.I)
RENAME_COLUMN = re.compile(rf"\bRENAME\s+(?:COLUMN\s+)?({IDENT})\s+TO\s+{IDENT}", re.I)
RENAME_TABLE = re.compile(r"^\s*RENAME\s+TO\b", re.I)
ADD_COLUMN = re.compile(rf"\bADD\s+(?:COLUMN\s+)?(?:IF\s+NOT\s+EXISTS\s+)?({IDENT})\s+(.*)", re.I | re.S)
ACK = re.compile(r"--\s*rollback-safe-drop:\s*([A-Za-z0-9_\"$.]+)", re.I)


def git(*args, cwd=None, check=True):
    cmd = ["git", *(["-C", str(cwd)] if cwd is not None else []), *args]
    return subprocess.run(
        cmd, capture_output=True, text=True, check=check, timeout=GIT_TIMEOUT_SECONDS
    ).stdout


def blank_lines(text):
    return re.sub(r"[^\n]", " ", text)


def strip_sql_comments(sql):
    """Blank -- and nested /* ... */ comments without moving any other character. Literals stay intact."""
    out = []
    pos = 0
    while True:
        token = LITERAL_OR_COMMENT_RE.search(sql, pos)
        if not token:
            out.append(sql[pos:])
            return "".join(out)
        out.append(sql[pos : token.start()])
        pos = token.end()
        if token.group() == "/*":
            depth = 1
            for mark in re.compile(r"/\*|\*/").finditer(sql, pos):
                depth += 1 if mark.group() == "/*" else -1
                if depth == 0:
                    pos = mark.end()
                    break
            else:
                pos = len(sql)
        if token.group() == "/*" or token.group().startswith("--"):
            out.append(blank_lines(sql[token.start() : pos]))
        else:
            out.append(token.group())


def unquote_literal(literal):
    """The text of a '...' or $tag$...$tag$ literal, or None for other forms."""
    if literal.startswith("'"):
        return literal[1:-1].replace("''", "'")
    if literal.startswith("$"):
        tag_end = literal.index("$", 1) + 1
        return literal[tag_end:-tag_end]
    return None


def literal_text(literal):
    """The text of any string literal, with the common E'' escapes decoded."""
    if literal[0] in "eE":
        escapes = {"n": "\n", "r": "\r", "t": "\t", "'": "''"}
        literal = re.sub(r"\\(.)", lambda e: escapes.get(e.group(1), e.group(1)), literal[1:], flags=re.S)
    return unquote_literal(literal)


def value_end(sql, start):
    """Where the value at start ends, with its operators: n + 1, now() - interval '1 day', f(x) or CASE ... END."""
    end = start
    depth = 0
    for token in VALUE_TOKEN_RE.finditer(sql, start):
        text = token.group().strip().upper()
        if text == ";" or (depth == 0 and text in VALUE_ENDS):
            break
        if text in ("(", "[", "CASE"):
            depth += 1
        elif text in (")", "]", "END"):
            depth -= 1
        end = token.end()
    return end


def read_concatenation(sql, literal):
    """Read 'a' || x || 'b', starting at its first literal. Returns every SQL text to check, and where it ends.

    A part that is not a string can be anything: a name, nothing, or the newline that ends a comment. It is read as a
    name on its own line, as the strings inside it (CASE ... THEN ', DROP COLUMN c' END), and alone.
    """
    named = [literal_text(literal.group())]
    filled = named[:]
    alone = []
    pos = literal.end()
    while concat := CONCAT_RE.match(sql, pos):
        start = concat.end()
        string = LITERAL_RE.match(sql, start)
        if string and string.group().startswith('"'):
            string = None
        if string:
            named.append(literal_text(string.group()))
            filled.append(named[-1])
            start = CAST_RE.match(sql, string.end()).end()
        pos = value_end(sql, start)
        unknown = sql[start:pos]
        if unknown.strip():
            alone.append(unknown)
            strings = [literal_text(s.group()) for s in LITERAL_RE.finditer(unknown) if not s.group().startswith('"')]
            named.append(UNKNOWN_PART)
            filled.append("\n".join(filter(None, strings)) or ("" if string else UNKNOWN_PART))
    return dict.fromkeys(["".join(named), "".join(filled), *alone]), pos


def readable_sql(sql, seen=None, *, join=True):
    """Blank comments, and empty the strings of ALTER TABLE statements, so that ";", "," and "(" can be read as SQL.

    A string in an ALTER TABLE statement is a value, such as DEFAULT ';'. Any other string can hold SQL (a DO body or
    EXECUTE text), so its text stays and gets the same treatment, after joining it with the strings that || adds to it.
    With join=False every string is read alone.

    The extra readings of joined text go in seen, because nested text would otherwise be read twice as often per level.
    """
    seen = set() if seen is None else seen
    sql = strip_sql_comments(sql)
    out = []
    pos = 0
    in_alter_table = False
    while token := LITERAL_OR_ALTER_RE.search(sql, pos):
        out.append(sql[pos : token.start()])
        text = token.group()
        pos = token.end()
        if text == ";" or text[0] in "aA":
            in_alter_table = text != ";"
            out.append(text)
        elif text.startswith('"'):
            out.append(text)
        elif in_alter_table:
            out.append("''")
        elif not join:
            out.append("'" + readable_sql(literal_text(text), join=False) + "'")
        else:
            (text, *others), pos = read_concatenation(sql, token)
            others = [other for other in others if other not in seen]
            seen.update(others)
            out.append("'" + "; ".join(readable_sql(t, seen) for t in [text, *others]) + "'")
    return "".join(out) + sql[pos:]


def bare(name):
    return name.split(".")[-1].strip().strip('"').lower()


def split_clauses(body):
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
    found = []
    # A value unknown here can end a comment or a string that the joined text leaves open. Strings read alone cover that.
    for statement in f"{readable_sql(sql)};{readable_sql(sql, join=False)}".split(";"):
        for pattern in (DROP_TABLE, DROP_VIEW, DROP_TYPE):
            for match in pattern.finditer(statement):
                found += [("drop", bare(n)) for n in re.split(r"\s*,\s*", match.group(1).strip())]
        for match in DROP_FUNCTION.finditer(statement):
            for item in split_clauses(match.group(1)):
                named = FUNC_ITEM.match(item)
                if named:
                    found.append(("drop", bare(named.group(1))))
        for match in ALTER_VIEW_RENAME.finditer(statement):
            found.append(("drop", bare(match.group(3) or match.group(1))))
        for match in ALTER_FUNCTION_RENAME.finditer(statement):
            found.append(("drop", bare(match.group(1))))
        for match in ALTER_TYPE_RENAME.finditer(statement):
            found.append(("drop", (match.group(2) or bare(match.group(1))).lower()))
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
    return list(dict.fromkeys(found))


def _existing_source_paths(base, cwd=None):
    out = git("ls-tree", "--name-only", base, "--", *SOURCE_PATHS, cwd=cwd, check=False)
    present = []
    found_roots = {line.strip() for line in out.splitlines() if line.strip()}
    for path in SOURCE_PATHS:
        if path in found_roots or any(p == path or p.startswith(path + "/") for p in found_roots):
            present.append(path)
    return present or list(SOURCE_PATHS)


def used_in_base(base, name, *, cwd=None, source_paths=None):
    paths = source_paths if source_paths is not None else _existing_source_paths(base, cwd=cwd)
    cmd = [
        "git",
        *(["-C", str(cwd)] if cwd is not None else []),
        "grep", "-l", "-i", "-w", "-F", "-e", name, base, "--",
        *paths,
        *(f":(exclude){d}" for d in MIGRATION_DIRS),
    ]
    out = subprocess.run(cmd, capture_output=True, text=True, timeout=GIT_TIMEOUT_SECONDS)
    return bool(out.stdout.strip())


def changed_migrations(base, *, cwd=None):
    names = git("diff", "--name-only", "--diff-filter=AM", f"{base}...HEAD", "--", *MIGRATION_DIRS, cwd=cwd)
    return [n for n in names.splitlines() if n.endswith(".sql")]


def check_files(git_root, base, paths, *, root=None):
    file_root = Path(root) if root is not None else Path(git_root)
    source_paths = _existing_source_paths(base, cwd=git_root)
    problems = []
    for path in paths:
        sql = (file_root / path).read_text(encoding="utf-8")
        acknowledged = {bare(m) for m in ACK.findall(sql)}
        for kind, name in findings(sql):
            if kind == "not-null":
                problems.append(
                    f"{path}: [production-read-incompatible] new NOT NULL column {name!r} has no DEFAULT; "
                    "add it nullable or with a default, backfill, then tighten in a later release"
                )
            elif name not in acknowledged and used_in_base(base, name, cwd=git_root, source_paths=source_paths):
                problems.append(
                    f"{path}: [production-read-incompatible] drops, renames or tightens {name!r}, which the live release still uses; "
                    "release the code change first, then drop it in a later release "
                    "(or add `-- rollback-safe-drop: " + name + "` if the name only matches unrelated code)"
                )
    return problems


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", default="", help="base commit (the live release)")
    args = parser.parse_args(argv)
    base = args.base.strip()
    if not base or base == ZERO or git("cat-file", "-t", base, check=False).strip() != "commit":
        print("no base commit to compare with; nothing to check")
        return 0
    problems = check_files(Path.cwd(), base, changed_migrations(base))
    for problem in problems:
        print(f"::error::{problem}")
    if problems:
        print("Migrations must stay compatible with the release that is live while they apply.")
        return 1
    print("added migrations are rollback-safe")
    return 0


if __name__ == "__main__":
    sys.exit(main())
