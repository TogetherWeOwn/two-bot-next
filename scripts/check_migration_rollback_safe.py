#!/usr/bin/env python3
"""Fail a PR or commit whose new/changed migration breaks the live release (expand/contract).

A production deploy ships all of main, and its migrations apply first, so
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
from collections.abc import Iterator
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
# PostgreSQL joins strings on separate lines, and an E'' string keeps its escapes on the next line.
NEXT_LINE = r"[ \t\f\v]*(?:--[^\n\r]*)?[\n\r](?:\s|--[^\n\r]*[\n\r])*"
# Any non-ASCII character can be part of a name, so also of a dollar tag.
WORD = r"\w\x80-\U0010ffff"
LITERAL = (
    rf"(?<![{WORD}$])[eE]'(?:[^'\\]|\\.|'')*'(?:{NEXT_LINE}'(?:[^'\\]|\\.|'')*')*"
    r"|'[^']*(?:''[^']*)*'"
    r'|"[^"]*(?:""[^"]*)*"'
    rf"|(?<![{WORD}$])(\$(?:[A-Za-z_\x80-\U0010ffff][{WORD}]*)?\$).*?\1"
)
LITERAL_RE = re.compile(LITERAL, re.S)
STRING_JOIN = re.compile(r"\s*(?:\|\|\s*(?:([A-Za-z_][\w$]*)\s*\|\|\s*)?|\n\s*)", re.I)
ESCAPE_RE = re.compile(
    r"\\(x[0-9A-Fa-f]{1,2}|u[0-9A-Fa-f]{4}|U[0-9A-Fa-f]{8}|[0-7]{1,3}|.)|''|'"
    + NEXT_LINE + "'", re.S
)
SQL_CHANGE = re.compile(
    r"\b(?:ALTER|DROP)\s+(?:TABLE|(?:MATERIALIZED\s+)?VIEW|FUNCTION|PROCEDURE|TYPE)\b", re.I
)
ALTER_TABLE_START = re.compile(r"\bALTER\s+TABLE\b", re.I)
QUOTED_DATA = re.compile(r"\bquote_(?:literal|nullable)\s*\(\s*$", re.I)
ENUM_LABEL = re.compile(r"\bRENAME\s+VALUE\s*$", re.I)
CAST = rf"(?:\s*::\s*[\w.]+(?:\s*\([\d\s,]*\)|\s*\[\d*\])*|\s*\b(?i:COLLATE)\s+{QUALIFIED})*"
CAST_RE = re.compile(CAST)
CONCAT_RE = re.compile(rf"{CAST}\s*\|\|\s*|[^\S\n]*\n\s*(?=')")
VALUE_TOKEN_RE = re.compile(LITERAL + r"|\s*[(\[]|[\w$.]+|\|\||.", re.S)
VALUE_ENDS = frozenset((",", ")", "]", "||", "USING", "INTO", "THEN", "LOOP", "WHEN", "ELSE", "END"))
UNKNOWN_PART = "\nunresolved\n"
LITERAL_OR_COMMENT_RE = re.compile(LITERAL + r"|--[^\n\r]*|/\*", re.S)
DROP_TABLE = re.compile(rf"\bDROP\s+TABLE\s+(?:IF\s+EXISTS\s+)?({QUALIFIED}(?:\s*,\s*{QUALIFIED})*)", re.I)
DROP_VIEW = re.compile(
    rf"\bDROP\s+(?:MATERIALIZED\s+)?VIEW\s+(?:IF\s+EXISTS\s+)?({QUALIFIED}(?:\s*,\s*{QUALIFIED})*)", re.I
)
DROP_FUNCTION = re.compile(
    r"\bDROP\s+(?:FUNCTION|PROCEDURE)\s+(?:IF\s+EXISTS\s+)?(.*)", re.I | re.S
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


def blank_lines(text: str) -> str:
    return re.sub(r"[^\n]", " ", text)


def strip_sql_comments(sql: str) -> str:
    """Blank -- and nested /* ... */ comments without moving any other character. Literals stay intact."""
    out: list[str] = []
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


def unquote_literal(literal: str) -> str | None:
    """The text of a '...' or $tag$...$tag$ literal, or None for other forms."""
    if literal.startswith("'"):
        return literal[1:-1].replace("''", "'")
    if literal.startswith("$"):
        tag_end = literal.index("$", 1) + 1
        return literal[tag_end:-tag_end]
    return None


def _unescape(escape: re.Match[str]) -> str:
    code = escape.group(1)
    if code is None:
        return "'" if escape.group() == "''" else ""
    if len(code) > 1 or code in "01234567":
        number = int(code, 8) if code[0] in "01234567" else int(code[1:], 16)
        return chr(number) if number <= sys.maxunicode else " "
    return {"b": "\b", "f": "\f", "n": "\n", "r": "\r", "t": "\t"}.get(code, code)


def _string_value(text: str, *, is_data: bool = False) -> str:
    if text[0] not in "eE":
        value = unquote_literal(text)
        if value is None:
            raise ValueError("expected a single-quoted or dollar-quoted SQL string")
        return value
    value = ESCAPE_RE.sub(_unescape, text[2:-1])
    if SQL_CHANGE.search(value) and not is_data:
        return value
    # Data such as quote_literal(E'\x3b'): an escaped separator must not split the SQL around it.
    return ESCAPE_RE.sub(lambda e: re.sub(r"[;,()]", " ", _unescape(e)), text[2:-1])


def value_end(sql: str, start: int) -> int:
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


def read_concatenation(sql: str, literal: re.Match[str]) -> tuple[list[str], int]:
    """Read 'a' || x || 'b', starting at its first literal. Returns every SQL text to check, and where it ends.

    A part that is not a string can be anything: a name, nothing, or the end of a comment. It is read as a name on its
    own line, as the strings inside it (CASE ... THEN ', DROP COLUMN c' END), and alone. The strings between two such
    parts are read alone too.
    """
    named = [_string_value(literal.group())]
    filled = named[:]
    runs = named[:]
    alone: list[str] = []
    pos = literal.end()
    while concat := CONCAT_RE.match(sql, pos):
        start = concat.end()
        string = LITERAL_RE.match(sql, start)
        if string and string.group().startswith('"'):
            string = None
        if string:
            named.append(_string_value(string.group()))
            filled.append(named[-1])
            runs[-1] += named[-1]
            cast = CAST_RE.match(sql, string.end())
            if cast is None:
                raise ValueError("expected an optional SQL cast after the literal")
            start = cast.end()
        pos = value_end(sql, start)
        unknown = sql[start:pos]
        if unknown.strip():
            alone.append(unknown)
            strings = [_string_value(s.group()) for s in LITERAL_RE.finditer(unknown) if not s.group().startswith('"')]
            named.append(UNKNOWN_PART)
            runs.append("")
            filled.append("\n".join(filter(None, strings)) or ("" if string else UNKNOWN_PART))
    return ["".join(named), "".join(filled), *alone, *runs], pos


def strip_comments(sql: str, joined: list[str] | None = None) -> str:
    """Blank comments, also those inside strings: a DO body or EXECUTE text is SQL too.

    A comment marker inside a string never hides the SQL after that string. A string in an ALTER TABLE statement is a
    value, such as DEFAULT E'\\x3b', so it is emptied: its ";", "," and "(" are not SQL.

    The result holds joined strings only up to a part that is not a string, such as quote_ident(t). The readings of the
    whole expression are added to joined.
    """
    cleaned = strip_sql_comments(sql)
    in_alter_table = False
    out: list[str] = []
    pos = joined_to = 0
    while literal := LITERAL_RE.search(cleaned, pos):
        between = cleaned[pos:literal.start()]
        out.append(between)
        pos = literal.end()
        if ";" in between:
            in_alter_table = False
        if ALTER_TABLE_START.search(between.rsplit(";", 1)[-1]):
            in_alter_table = True
        if literal.group().startswith('"'):
            # A ";" in here never ends a statement, and findings() splits on it.
            out.append(literal.group().replace(";", " "))
            continue
        if in_alter_table:
            out.append("''")
            continue
        if ENUM_LABEL.search(cleaned, 0, literal.start()):
            out.append("'" + _string_value(literal.group()) + "'")
            continue

        if joined is not None and literal.start() >= joined_to:
            texts, joined_to = read_concatenation(cleaned, literal)
            joined.extend(texts)

        # Comment boundaries in EXECUTE belong to the assembled SQL string.
        is_data = bool(QUOTED_DATA.search(between))
        parts = [_string_value(literal.group(), is_data=is_data)]
        while join := STRING_JOIN.match(cleaned, pos):
            following = LITERAL_RE.match(cleaned, join.end())
            if not following or following.group().startswith('"'):
                break
            if join.group(1):
                # A nonliteral between the comment delimiters is not SQL to scan.
                if "/*" not in parts[-1] or "*/" not in following.group():
                    break
                parts.append(" ")
            parts.append(_string_value(following.group()))
            pos = following.end()
        out.append("'" + strip_comments("".join(parts), joined) + "'")
    return "".join(out) + cleaned[pos:]


def bare(name: str) -> str:
    return name.split(".")[-1].strip().strip('"').lower()


def split_clauses(body: str) -> list[str]:
    clauses: list[str] = []
    depth = 0
    current: list[str] = []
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


def readable_statements(sql: str) -> Iterator[str]:
    """The statements in sql, then those in every reading of its joined strings. Each text is read once."""
    texts = {sql: None}
    queue = [sql]
    for text in queue:
        joined: list[str] = []
        yield from strip_comments(text, joined).split(";")
        new = [t for t in dict.fromkeys(joined) if t not in texts]
        texts.update(dict.fromkeys(new))
        queue.extend(new)


def findings(sql: str) -> list[tuple[str, str]]:
    found: list[tuple[str, str]] = []
    for statement in readable_statements(sql):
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
    if out.returncode > 1:  # 1 is "not found". Anything else is a search that did not run.
        out.check_returncode()
    return bool(out.stdout.strip())


def changed_migrations(base, *, cwd=None):
    names = git("diff", "--name-only", "--diff-filter=AMR", f"{base}...HEAD", "--", *MIGRATION_DIRS, cwd=cwd)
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
