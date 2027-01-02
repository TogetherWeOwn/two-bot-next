#!/usr/bin/env python3
"""Fail a PR or commit whose new/changed migration breaks the live release (expand/contract).

A production deploy ships all of main, and its migrations apply first, so
the release still serving must keep working on the new schema. For each
new or changed migration file since --base this refuses:

* DROP TABLE, DROP [MATERIALIZED] VIEW, DROP FUNCTION, DROP TYPE,
  DROP [COLUMN], RENAME COLUMN/TABLE/VIEW/FUNCTION/TYPE/ENUM VALUE,
  ALTER COLUMN ... TYPE and ALTER COLUMN ... SET NOT NULL of a name the base
  source (what is live) still uses outside the migration files;
* ADD COLUMN ... NOT NULL without a DEFAULT (old code cannot fill it);
* DO blocks, functions, procedures or EXECUTE statements whose SQL cannot be
  read and proven safe.

A name the base source no longer mentions was released unused, so dropping
it is the contract step. Generic names that other code legitimately uses can
be acknowledged in the migration with `-- rollback-safe-drop: <name>`.

Only this repository's source is searched: a column that two-web-next still
reads needs the same expand/contract care, which this check cannot see.
"""

from __future__ import annotations

import argparse
from collections import deque
from collections.abc import Iterable, Sequence
from itertools import product
from pathlib import Path
import re
import subprocess
import sys
from typing import Final, TypeVar

MIGRATION_DIRS = ("crates/cutover/migrations", "crates/store/migrations")
SOURCE_PATHS = ("crates", "wrangler/src", "sql")
ZERO = "0" * 40
GIT_TIMEOUT_SECONDS = 30

BLANK = "\x01"
UNKNOWN_TEXT = "\0"
UNKNOWN_IDENT = "\x02"
UNKNOWN_LITERAL = "\x03"
UNKNOWN_MARKERS = (UNKNOWN_TEXT, UNKNOWN_IDENT, UNKNOWN_LITERAL)
MAX_EVAL_VARIANTS = 64


class _NullType:
    pass


_NULL: Final = _NullType()
EvalVal = str | _NullType
Finding = tuple[str, str]
SeenKey = tuple[str, str] | tuple[str, bool, str]
PendingQueue = deque[tuple[str, bool]]
T = TypeVar("T")

IDENT = rf'(?:"(?:[^"]|"")+"|[A-Za-z_{UNKNOWN_IDENT}][A-Za-z0-9_${UNKNOWN_IDENT}]*)'
QUALIFIED = rf"{IDENT}(?:\s*\.\s*{IDENT})*"
# PostgreSQL joins strings on separate lines, and an E'' string keeps its escapes on the next line.
NEXT_LINE = r"[ \t\f\v]*(?:--[^\n\r]*)?[\n\r](?:\s|--[^\n\r]*[\n\r])*"
# Any non-ASCII character can be part of a name, so also of a dollar tag.
WORD = r"\w\x80-\U0010ffff"
SINGLE_QUOTED_STR = (
    rf"(?:(?<![{WORD}$])[eE]'(?:[^'\\]|\\.|'')*'(?:{NEXT_LINE}'(?:[^'\\]|\\.|'')*')*"
    r"|'[^']*(?:''[^']*)*')"
)
LITERAL = (
    rf"(?<![{WORD}$])[eE]'(?:[^'\\]|\\.|'')*'(?:{NEXT_LINE}'(?:[^'\\]|\\.|'')*')*"
    r"|'[^']*(?:''[^']*)*'"
    r'|"[^"]*(?:""[^"]*)*"'
    rf"|(?<![{WORD}$])(\$(?:[A-Za-z_\x80-\U0010ffff][{WORD}]*)?\$).*?\1"
)
LITERAL_RE = re.compile(LITERAL, re.S)
LITERAL_OR_COMMENT_RE = re.compile(LITERAL + r"|--[^\n\r]*|/\*", re.S)
ADJACENT_STRINGS_RE = re.compile(rf"{SINGLE_QUOTED_STR}(?:[ \t\r]*\n\s*{SINGLE_QUOTED_STR})+", re.S)
ESCAPE_OR_QUOTE_RE = re.compile(
    r"''|'" + NEXT_LINE + r"'|\\(?:U[0-9a-fA-F]{8}|u[0-9a-fA-F]{4}|x[0-9a-fA-F]{1,2}|[0-7]{1,3}|.)", re.S
)
PLPGSQL_KEYWORD_RE = re.compile(
    r"(?:DECLARE|BEGIN|IF|ELSIF|ELSEIF|ELSE|CASE|WHEN|FOREACH|FOR|WHILE|LOOP|EXCEPTION|END)\b", re.I
)
BLOCK_LABEL_RE = re.compile(r'^(?:<<\s*(?:"(?:[^"]|"")+"|\w+)\s*>>\s*)+')
SAFE_CAST_RE = re.compile(r"\s*::\s*(?:pg_catalog\s*\.\s*)?(?:text|varchar|character\s+varying)\s*$", re.I)
SAFE_COLLATE_RE = re.compile(rf"\s+\bCOLLATE\s+{QUALIFIED}\s*$", re.I)
SAFE_CAST_AS_RE = re.compile(r"\s+AS\s+(?:pg_catalog\s*\.\s*)?(?:text|varchar|character\s+varying)\s*$", re.I)
FORMAT_SPEC_RE = re.compile(r"%(%|(?:(\d+)\$)?(-)?(\*(?:\d+\$)?|\d+)?([sIL])|.)|%", re.S)
ASSIGN_TARGET_RE = re.compile(
    rf"^\s*({IDENT}(?:\s*\.\s*{IDENT}|\s*\[[^\]]*\])*)\s*:?=",
    re.I | re.S,
)
INTO_TARGET_RE = re.compile(
    rf"\bINTO\s+(?:STRICT\s+)?({IDENT}(?:\s*[.,]\s*{IDENT})*)",
    re.I | re.S,
)
QUOTED_KEYWORDS = frozenset({
    "check",
    "column",
    "constraint",
    "default",
    "exists",
    "expression",
    "foreign",
    "identity",
    "if",
    "not",
    "primary",
    "to",
    "unique",
})

CREATE_ROUTINE = re.compile(r"^\s*CREATE\s+(?:OR\s+REPLACE\s+)?(?:FUNCTION|PROCEDURE)\b", re.I)
DROP_TABLE = re.compile(rf"^\s*DROP\s+TABLE\s+(?:IF\s+EXISTS\s+)?({QUALIFIED}(?:\s*,\s*{QUALIFIED})*)", re.I)
DROP_VIEW = re.compile(
    rf"^\s*DROP\s+(?:MATERIALIZED\s+)?VIEW\s+(?:IF\s+EXISTS\s+)?({QUALIFIED}(?:\s*,\s*{QUALIFIED})*)", re.I
)
DROP_FUNCTION = re.compile(
    r"^\s*DROP\s+(?:FUNCTION|PROCEDURE)\s+(?:IF\s+EXISTS\s+)?(.*)", re.I | re.S
)
FUNC_ITEM = re.compile(rf"^\s*({QUALIFIED})(?=\s|\(|$|;)", re.I)
DROP_TYPE = re.compile(
    rf"^\s*DROP\s+TYPE\s+(?:IF\s+EXISTS\s+)?({QUALIFIED}(?:\s*,\s*{QUALIFIED})*)", re.I
)
ALTER_TABLE = re.compile(rf"^\s*ALTER\s+TABLE\s+(?:IF\s+EXISTS\s+)?(?:ONLY\s+)?({QUALIFIED})\s+(.*)", re.I | re.S)
ALTER_VIEW_RENAME = re.compile(
    rf"^\s*ALTER\s+(?:MATERIALIZED\s+)?VIEW\s+(?:IF\s+EXISTS\s+)?({QUALIFIED})\s+RENAME\s+(?:(COLUMN\s+)?({IDENT})\s+TO\b|TO\b)",
    re.I,
)
ALTER_FUNCTION_RENAME = re.compile(
    rf"^\s*ALTER\s+(?:FUNCTION|PROCEDURE)\s+({QUALIFIED})(?:\s*\([^)]*\))?\s+RENAME\s+TO\b", re.I
)
ALTER_TYPE_RENAME = re.compile(
    rf"^\s*ALTER\s+TYPE\s+({QUALIFIED})\s+RENAME\s+(?:(VALUE)\s+(.*)|TO\b)",
    re.I | re.S,
)
DROP_COLUMN = re.compile(
    rf"\bDROP\s+(?:COLUMN\s+)?(?:IF\s+EXISTS\s+)?(?!(?:COLUMN|CONSTRAINT|DEFAULT|NOT|IDENTITY|EXPRESSION)\b)({IDENT})", re.I
)
TIGHTEN_COLUMN = re.compile(
    rf"\bALTER\s+(?:COLUMN\s+)?({IDENT})\s+(?:SET\s+DATA\s+TYPE|TYPE|SET\s+NOT\s+NULL)\b", re.I
)
RENAME_COLUMN = re.compile(rf"\bRENAME\s+(?:COLUMN\s+)?(?!CONSTRAINT\b)({IDENT})\s+TO\s+{IDENT}", re.I)
RENAME_TABLE = re.compile(r"^\s*RENAME\s+TO\b", re.I)
ADD_COLUMN = re.compile(
    rf"\bADD\s+(?:COLUMN\s+)?(?:IF\s+NOT\s+EXISTS\s+)?(?!(?:CONSTRAINT|PRIMARY|UNIQUE|FOREIGN|CHECK|EXCLUDE)\b)({IDENT})\s+(.*)",
    re.I | re.S,
)
SAFE_EXECUTE_VERB_RE = re.compile(
    r"^\s*\(*\s*(?:SELECT|WITH|VALUES|INSERT|UPDATE|DELETE|MERGE|GRANT|REVOKE|CREATE|COMMENT|"
    r"ANALYZE|VACUUM|LOCK|SET|RESET|NOTIFY|REFRESH|REINDEX|PERFORM|CALL|DISCARD|CLUSTER|"
    r"CHECKPOINT|TRUNCATE|BEGIN|COMMIT|ROLLBACK|SAVEPOINT|RELEASE|PREPARE|DEALLOCATE|"
    r"LISTEN|UNLISTEN|COPY|EXPLAIN)\b",
    re.I,
)
SAFE_DROP_KIND_RE = re.compile(
    r"^\s*DROP\s+(?:INDEX|TRIGGER|RULE|POLICY|SEQUENCE|CONSTRAINT|EXTENSION|OWNED|SCHEMA|DOMAIN|"
    r"OPERATOR|COLLATION|CAST|EVENT\s+TRIGGER|PUBLICATION|SUBSCRIPTION|STATISTICS|"
    r"TEXT\s+SEARCH|AGGREGATE|FOREIGN|USER\s+MAPPING|SERVER|TABLESPACE|ROLE|USER|GROUP|DATABASE)\b",
    re.I,
)
SAFE_ALTER_KIND_RE = re.compile(
    r"^\s*ALTER\s+(?:INDEX|SEQUENCE|TRIGGER|RULE|POLICY|SCHEMA|ROLE|USER|GROUP|DATABASE|EXTENSION|"
    r"DOMAIN|OPERATOR|COLLATION|EVENT\s+TRIGGER|PUBLICATION|SUBSCRIPTION|STATISTICS|"
    r"TEXT\s+SEARCH|AGGREGATE|FOREIGN|USER\s+MAPPING|SERVER|TABLESPACE|DEFAULT\s+PRIVILEGES|SYSTEM)\b",
    re.I,
)
SAFE_ALTER_OTHER_ACTION_RE = re.compile(
    rf"^\s*ALTER\s+(?:(?:MATERIALIZED\s+)?VIEW|FUNCTION|PROCEDURE|TYPE)\s+(?:IF\s+EXISTS\s+)?"
    rf"{QUALIFIED}(?:\s*\([^)]*\))?\s+(?:OWNER\s+TO\b|SET\s*\(|SET\s+SCHEMA\b|RESET\s*\(|ADD\s+VALUE\b)",
    re.I,
)
SAFE_ALTER_TABLE_CLAUSE_RE = re.compile(
    rf"^\s*(?:"
    rf"ALTER\s+(?:COLUMN\s+)?{IDENT}\s+(?:DROP\s+(?:DEFAULT|NOT\s+NULL|IDENTITY|EXPRESSION)"
    rf"|SET\s+(?:DEFAULT\b|STATISTICS\b|STORAGE\b|COMPRESSION\b)|RESET\s*\()"
    rf"|DROP\s+CONSTRAINT\s+(?:IF\s+EXISTS\s+)?{IDENT}(?:\s+(?:RESTRICT|CASCADE))?\s*$"
    rf"|RENAME\s+CONSTRAINT\s+{IDENT}\s+TO\s+{IDENT}\s*$"
    rf"|VALIDATE\s+CONSTRAINT\s+{IDENT}\s*$"
    rf"|ATTACH\s+PARTITION\s+{QUALIFIED}(?:\s+(?:FOR\s+VALUES\b|DEFAULT\b)|\s*$)"
    rf"|ADD\s+(?:CONSTRAINT\s+{IDENT}\s+)?(?:CHECK|UNIQUE|PRIMARY\s+KEY|FOREIGN\s+KEY|EXCLUDE)\b"
    rf"|OWNER\s+TO\s+{IDENT}\s*$"
    rf"|(?:ENABLE|DISABLE)\s+(?:(?:REPLICA|ALWAYS)\s+)?(?:TRIGGER|RULE)\s+{IDENT}\s*$"
    rf")",
    re.I | re.S,
)
EMBEDDED_CALL_RE = re.compile(r"(?:pg_catalog\s*\.\s*)?\b(?:format|concat|concat_ws|replace)\s*\(", re.I)
CONCAT_STOP_LEFT_RE = re.compile(
    r"[,;]|\b(?:SELECT|PERFORM|CALL|RETURN|VALUES|WHERE|SET|THEN|ELSE|WHEN|AND|OR)\b|:=|=",
    re.I,
)
CONCAT_STOP_RIGHT_RE = re.compile(
    r"[,;]|\b(?:USING|INTO|THEN|LOOP|WHEN|ELSE|END|AS|FROM|WHERE|AND|OR)\b",
    re.I,
)
ACK = re.compile(r"--\s*rollback-safe-drop:\s*([A-Za-z0-9_\"$.]+)", re.I)


def git(*args: str, cwd: Path | str | None = None, check: bool = True) -> str:
    cmd = ["git", *(["-C", str(cwd)] if cwd is not None else []), *args]
    return subprocess.run(
        cmd, capture_output=True, text=True, check=check, timeout=GIT_TIMEOUT_SECONDS
    ).stdout


def shorten(stmt: str, limit: int = 90) -> str:
    text = " ".join(stmt.split())
    return text if len(text) <= limit else text[: limit - 3] + "..."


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


def literal_text(literal: str) -> str | None:
    """The text of a '...', E'...' or $tag$...$tag$ string literal, or None for other forms."""
    if not literal:
        return None
    if literal[0] in "eE" and len(literal) >= 3 and literal[1] == "'":
        body = literal[2:-1]
        invalid = False

        def decode(match: re.Match[str]) -> str:
            nonlocal invalid
            token = match.group()
            if token == "''":
                return "'"
            if token.startswith("'"):
                return ""
            seq = token[1:]
            simple = {"b": "\b", "f": "\f", "n": "\n", "r": "\r", "t": "\t"}
            if seq in simple:
                return simple[seq]
            if seq[0] in "xXuU" and len(seq) > 1:
                code = int(seq[1:], 16)
            elif seq[0] in "01234567":
                code = int(seq, 8)
            else:
                return seq
            if not 1 <= code <= 0x10FFFF:
                invalid = True
                return ""
            return chr(code)

        decoded = ESCAPE_OR_QUOTE_RE.sub(decode, body)
        return None if invalid else decoded
    return unquote_literal(literal)


def mask_literals(sql: str) -> str:
    """Blank literals and quoted identifiers without moving any other character."""
    return LITERAL_RE.sub(lambda m: BLANK * len(m.group()), sql)


def mask_string_literals(sql: str) -> str:
    """Blank string literals without moving any other character, keeping quoted identifiers."""
    return LITERAL_RE.sub(lambda m: m.group() if m.group().startswith('"') else BLANK * len(m.group()), sql)


def mask_nested(sql: str) -> str:
    """mask_literals, and also blank everything inside (...) and [...]."""
    masked = mask_literals(sql)
    out: list[str] = []
    pos = depth = 0
    for bracket in re.finditer(r"[()\[\]]", masked):
        if bracket.group() in "([":
            if depth == 0:
                out.append(masked[pos : bracket.end()])
                pos = bracket.end()
            depth += 1
        elif depth:
            depth -= 1
            if depth == 0:
                out.append(BLANK * (bracket.start() - pos))
                pos = bracket.start()
    out.append(BLANK * (len(masked) - pos) if depth else masked[pos:])
    return "".join(out)


def mask_case_and_nested(sql: str) -> str:
    """mask_nested, and also blank everything inside top-level CASE ... END expressions."""
    masked = mask_nested(sql)
    out: list[str] = []
    pos = depth = 0
    for mark in re.finditer(r"\b(?:CASE|END)\b", masked, re.I):
        if mark.group().upper() == "CASE":
            if depth == 0:
                out.append(masked[pos : mark.end()])
                pos = mark.end()
            depth += 1
        elif depth:
            depth -= 1
            if depth == 0:
                out.append(BLANK * (mark.start() - pos))
                pos = mark.start()
    out.append(BLANK * (len(masked) - pos) if depth else masked[pos:])
    return "".join(out)


def normalize_sql(sql: str, *, lowercase_outside: bool = False) -> str:
    """Collapse whitespace only outside SQL string literals, dollar-quotes, and quoted identifiers."""
    out: list[str] = []
    pos = 0
    matches: list[re.Match[str] | None] = [*LITERAL_RE.finditer(sql), None]
    for literal in matches:
        plain = re.sub(r"\s+", " ", sql[pos : literal.start() if literal else len(sql)])
        out.append(plain.lower() if lowercase_outside else plain)
        if literal:
            out.append(literal.group())
            pos = literal.end()
    return "".join(out).strip()


def normalize_expr(expr: str) -> str:
    """Canonicalize SQL expression while preserving exact literal and quoted-identifier contents."""
    norm = normalize_sql(strip_sql_comments(expr).strip().rstrip(";"), lowercase_outside=True)
    out: list[str] = []
    pos = 0
    matches: list[re.Match[str] | None] = [*LITERAL_RE.finditer(norm), None]
    for literal in matches:
        plain = norm[pos : literal.start() if literal else len(norm)]
        out.append(re.sub(r" (?=[,)])|(?<=\() ", "", plain))
        if literal:
            out.append(literal.group())
            pos = literal.end()
    return "".join(out).strip()


def extract_balanced_parens(text: str, open_idx: int) -> tuple[str, int]:
    """Given index of '(' in text, return (inner_text, index_after_close_paren)."""
    depth = 0
    for paren in re.compile(r"[()]").finditer(mask_literals(text), open_idx):
        depth += 1 if paren.group() == "(" else -1
        if depth == 0:
            return text[open_idx + 1 : paren.start()], paren.end()
    return text[open_idx + 1 :], len(text)


def strip_outer_parens(expr: str) -> str:
    s = expr.strip()
    while s.startswith("(") and s.endswith(")"):
        inner, end_pos = extract_balanced_parens(s, 0)
        if end_pos == len(s):
            s = inner.strip()
        else:
            break
    return s


def _split_at(text: str, masked: str, pattern: str) -> list[str]:
    parts: list[str] = []
    pos = 0
    for separator in re.finditer(pattern, masked, re.I):
        parts.append(text[pos : separator.start()].strip())
        pos = separator.end()
    parts.append(text[pos:].strip())
    return [p for p in parts if p]


def split_top_level_statements(sql: str) -> list[str]:
    """Split comment-stripped SQL on semicolons outside quotes and dollar-quoted strings."""
    cleaned = strip_sql_comments(sql)
    return _split_at(cleaned, mask_literals(cleaned), ";")


def split_top_level_commas(text: str) -> list[str]:
    return _split_at(text, mask_nested(text), ",")


def _first_top_level(text: str, keyword: str) -> re.Match[str] | None:
    masked = mask_case_and_nested(text) if keyword.upper() == "THEN" else mask_nested(text)
    return re.search(rf"\b{keyword}\b", masked, re.I)


def _quote_ident(text: str) -> str:
    if re.fullmatch(r"[a-z_][a-z0-9_$]*", text) and text not in QUOTED_KEYWORDS:
        return text
    return '"' + text.replace('"', '""') + '"'


def _has_unknown(value: str) -> bool:
    return any(marker in value for marker in UNKNOWN_MARKERS)


def _combine_variants(variant_lists: Sequence[Sequence[T]]) -> list[tuple[T, ...]] | None:
    total = 1
    for group in variant_lists:
        total *= len(group)
        if total > MAX_EVAL_VARIANTS:
            return None
    return list(product(*variant_lists))


def _parse_case_branches(expr: str) -> list[str] | None:
    masked = mask_nested(expr)
    tokens = list(re.finditer(r"\b(?:CASE|WHEN|THEN|ELSE|END)\b", masked, re.I))
    if not tokens or tokens[0].group().upper() != "CASE" or tokens[0].start() != 0:
        return None
    depth = 0
    branches: list[str] = []
    active_start: int | None = None
    has_else = False
    for token in tokens:
        word = token.group().upper()
        if word == "CASE":
            depth += 1
            continue
        if word == "END":
            if depth == 1:
                if active_start is not None:
                    branches.append(expr[active_start : token.start()].strip())
                if token.end() != len(expr):
                    return None
                if not has_else:
                    branches.append("")
                return branches
            depth -= 1
            continue
        if depth != 1:
            continue
        if word in ("WHEN", "ELSE") and active_start is not None:
            branches.append(expr[active_start : token.start()].strip())
            active_start = None
        if word == "THEN":
            active_start = token.end()
        elif word == "ELSE":
            has_else = True
            active_start = token.end()
    return None


def _eval_format(fmt_val: EvalVal, arg_vals: Sequence[EvalVal], *, typed_unknowns: bool) -> str:
    if isinstance(fmt_val, _NullType) or _has_unknown(fmt_val):
        return UNKNOWN_TEXT
    uses_positional = False
    uses_sequential = False
    seq_index = 0
    invalid = False

    def fill(match: re.Match[str]) -> str:
        nonlocal uses_positional, uses_sequential, seq_index, invalid
        raw = match.group()
        if raw == "%%":
            return "%"
        pos_str, flag, width, spec = match.group(2), match.group(3), match.group(4), match.group(5)
        if not spec or flag or width:
            invalid = True
            return UNKNOWN_TEXT
        if pos_str is not None:
            uses_positional = True
            idx = int(pos_str) - 1
        else:
            uses_sequential = True
            idx = seq_index
            seq_index += 1
        if uses_positional and uses_sequential:
            invalid = True
            return UNKNOWN_TEXT
        if not 0 <= idx < len(arg_vals):
            invalid = True
            return UNKNOWN_TEXT
        val = arg_vals[idx]
        if spec == "s":
            if isinstance(val, _NullType):
                return ""
            return UNKNOWN_TEXT if UNKNOWN_TEXT in val else val
        if spec == "I":
            if isinstance(val, _NullType):
                invalid = True
                return UNKNOWN_TEXT
            if _has_unknown(val):
                return UNKNOWN_IDENT if typed_unknowns else UNKNOWN_TEXT
            return _quote_ident(val)
        if isinstance(val, _NullType):
            return "NULL"
        if _has_unknown(val):
            return UNKNOWN_LITERAL if typed_unknowns else UNKNOWN_TEXT
        return "'" + val.replace("'", "''") + "'"

    rendered = FORMAT_SPEC_RE.sub(fill, fmt_val)
    return UNKNOWN_TEXT if invalid else rendered


def _eval_text_variants(
    expr: str,
    variables: dict[str, str],
    schema: str,
    *,
    allow_case_branches: bool,
    typed_unknowns: bool,
) -> tuple[str, ...]:
    expr = strip_outer_parens(expr)
    if not expr:
        return ("",)
    # 0515_two_rank_web_views.sql selects the schema this way; production always runs in public.
    by_schema = re.fullmatch(
        r"case current_schema\(\) when 'public' then ('[^']*') else [^']*'[^']*' end", normalize_expr(expr)
    )
    if by_schema:
        unquoted = unquote_literal(by_schema.group(1))
        return (unquoted,) if schema == "public" and unquoted is not None else (UNKNOWN_TEXT,)
    parts = _split_at(expr, mask_case_and_nested(expr), r"\|\|")
    if len(parts) > 1:
        part_variants = [
            _eval_text_variants(
                part, variables, schema, allow_case_branches=allow_case_branches, typed_unknowns=typed_unknowns
            )
            for part in parts
        ]
        combos = _combine_variants(part_variants)
        if combos is None:
            return (UNKNOWN_TEXT,)
        return tuple(dict.fromkeys("".join(combo) for combo in combos))
    for suffix_re in (SAFE_CAST_RE, SAFE_COLLATE_RE):
        suffix = suffix_re.search(expr)
        if suffix:
            return _eval_text_variants(
                expr[: suffix.start()],
                variables,
                schema,
                allow_case_branches=allow_case_branches,
                typed_unknowns=typed_unknowns,
            )
    cast_call = re.match(r"CAST\s*\(", expr, re.I)
    if cast_call:
        inner, end = extract_balanced_parens(expr, cast_call.end() - 1)
        if end == len(expr):
            as_match = SAFE_CAST_AS_RE.search(mask_case_and_nested(inner))
            if as_match:
                return _eval_text_variants(
                    inner[: as_match.start()],
                    variables,
                    schema,
                    allow_case_branches=allow_case_branches,
                    typed_unknowns=typed_unknowns,
                )
    if allow_case_branches and re.match(r"CASE\b", expr, re.I):
        branches = _parse_case_branches(expr)
        if branches is not None:
            results: list[str] = []
            for branch in branches:
                if not branch:
                    results.append("")
                else:
                    results.extend(
                        _eval_text_variants(
                            branch,
                            variables,
                            schema,
                            allow_case_branches=allow_case_branches,
                            typed_unknowns=typed_unknowns,
                        )
                    )
                if len(results) > MAX_EVAL_VARIANTS:
                    return (UNKNOWN_TEXT,)
            return tuple(dict.fromkeys(results))
    if LITERAL_RE.fullmatch(expr):
        if expr.startswith('"'):
            return (variables.get(bare(expr), UNKNOWN_TEXT),)
        text = literal_text(expr)
        return (UNKNOWN_TEXT,) if text is None else (text,)
    if ADJACENT_STRINGS_RE.fullmatch(expr):
        raw_pieces = [literal_text(m.group()) for m in LITERAL_RE.finditer(expr)]
        pieces: list[str] = []
        for piece in raw_pieces:
            if piece is None:
                return (UNKNOWN_TEXT,)
            pieces.append(piece)
        return ("".join(pieces),)
    if re.fullmatch(r"\w+", expr):
        return (variables.get(expr.lower(), UNKNOWN_TEXT),)
    call = re.match(
        r"(?:pg_catalog\s*\.\s*)?(format|concat|concat_ws|replace|quote_ident|quote_literal|quote_nullable|chr)\s*\(",
        expr,
        re.I,
    )
    if not call:
        return (UNKNOWN_TEXT,)
    inner, end = extract_balanced_parens(expr, call.end() - 1)
    if end != len(expr):
        return (UNKNOWN_TEXT,)
    raw_args = split_top_level_commas(inner)
    name = call.group(1).lower()
    if name == "chr":
        if len(raw_args) != 1 or not re.fullmatch(r"[+-]?\d+", raw_args[0].strip()):
            return (UNKNOWN_TEXT,)
        code = int(raw_args[0].strip())
        return (chr(code),) if 1 <= code <= 0x10FFFF else (UNKNOWN_TEXT,)

    def eval_arg(arg: str) -> tuple[EvalVal, ...]:
        if re.fullmatch(r"NULL", arg.strip(), re.I):
            return (_NULL,)
        return _eval_text_variants(
            arg, variables, schema, allow_case_branches=allow_case_branches, typed_unknowns=typed_unknowns
        )

    arg_variants = [eval_arg(arg) for arg in raw_args]
    combos = _combine_variants(arg_variants)
    if combos is None:
        return (UNKNOWN_TEXT,)
    if name == "quote_ident" and len(raw_args) == 1:
        out: list[str] = []
        for (val,) in combos:
            if isinstance(val, _NullType):
                out.append(UNKNOWN_TEXT)
            elif _has_unknown(val):
                out.append(UNKNOWN_IDENT if typed_unknowns else UNKNOWN_TEXT)
            else:
                out.append(_quote_ident(val))
        return tuple(dict.fromkeys(out))
    if name in ("quote_literal", "quote_nullable") and len(raw_args) == 1:
        out = []
        for (val,) in combos:
            if isinstance(val, _NullType):
                out.append("NULL" if name == "quote_nullable" else UNKNOWN_TEXT)
            elif _has_unknown(val):
                out.append(UNKNOWN_LITERAL if typed_unknowns else UNKNOWN_TEXT)
            else:
                out.append("'" + val.replace("'", "''") + "'")
        return tuple(dict.fromkeys(out))
    if name == "replace" and len(raw_args) == 3:
        out = []
        for v0, v1, v2 in combos:
            if (
                isinstance(v0, _NullType)
                or isinstance(v1, _NullType)
                or isinstance(v2, _NullType)
                or _has_unknown(v0)
                or _has_unknown(v1)
                or _has_unknown(v2)
            ):
                out.append(UNKNOWN_TEXT)
            else:
                out.append(v0.replace(v1, v2))
        return tuple(dict.fromkeys(out))
    if name == "concat":
        out = ["".join("" if isinstance(v, _NullType) else v for v in combo) for combo in combos]
        return tuple(dict.fromkeys(out))
    if name == "concat_ws" and len(raw_args) >= 1:
        out = []
        for sep, *items in combos:
            if isinstance(sep, _NullType) or _has_unknown(sep):
                out.append(UNKNOWN_TEXT)
                continue
            str_items: list[str] = []
            bad = False
            for item in items:
                if isinstance(item, _NullType):
                    continue
                if _has_unknown(item):
                    bad = True
                    break
                str_items.append(item)
            out.append(UNKNOWN_TEXT if bad else sep.join(str_items))
        return tuple(dict.fromkeys(out))
    if name == "format" and len(raw_args) >= 1:
        out = [_eval_format(fmt_val, arg_vals, typed_unknowns=typed_unknowns) for fmt_val, *arg_vals in combos]
        return tuple(dict.fromkeys(out))
    return (UNKNOWN_TEXT,)


def eval_text(expr: str, variables: dict[str, str], schema: str) -> str:
    """Evaluate a PL/pgSQL text expression. Every part that is not a known constant becomes UNKNOWN_TEXT."""
    return _eval_text_variants(expr, variables, schema, allow_case_branches=False, typed_unknowns=False)[0]


def eval_text_variants(expr: str, variables: dict[str, str], schema: str, *, typed_unknowns: bool = True) -> tuple[str, ...]:
    """Evaluate all static branch variants of a PL/pgSQL text expression."""
    return _eval_text_variants(expr, variables, schema, allow_case_branches=True, typed_unknowns=typed_unknowns)


class PlpgsqlNode:
    """One statement, or one BEGIN/IF/CASE/LOOP with a list of (condition, nodes) branches."""

    def __init__(self, kind: str, text: str = "", condition: str = "") -> None:
        self.kind: str = kind
        self.text: str = text
        self.branches: list[tuple[str, list[PlpgsqlNode]]] = [(condition, [])]


def parse_plpgsql(body: str) -> tuple[list[str], list[PlpgsqlNode]]:
    """Split a PL/pgSQL body into (declarations, top-level nodes). Raises ValueError when it cannot."""
    declarations: list[str] = []
    root = PlpgsqlNode("root")
    stack: list[PlpgsqlNode] = [root]
    declaring = False

    def upto(text: str, keyword: str) -> tuple[str, str]:
        found = _first_top_level(text, keyword)
        if not found:
            raise ValueError(f"no {keyword} after `{shorten(text)}`")
        return text[: found.start()].strip(), text[found.end() :].lstrip()

    def push(node: PlpgsqlNode) -> None:
        stack[-1].branches[-1][1].append(node)
        if node.kind != "statement":
            stack.append(node)

    for rest in split_top_level_statements(body):
        while rest:
            rest = BLOCK_LABEL_RE.sub("", rest)
            keyword = PLPGSQL_KEYWORD_RE.match(rest)
            word = keyword.group().upper() if keyword else ""
            after = rest[len(word) :].lstrip()
            if declaring and word != "BEGIN":
                declarations.append(rest)
                break
            if word == "DECLARE":
                declaring, rest = True, after
            elif word == "BEGIN":
                declaring, rest = False, after
                push(PlpgsqlNode("block"))
            elif word in ("FOR", "FOREACH", "WHILE", "LOOP"):
                header, rest = upto(rest, "LOOP")
                push(PlpgsqlNode("loop", header))
            elif word == "IF":
                condition, rest = upto(after, "THEN")
                push(PlpgsqlNode("if", condition=condition))
            elif word in ("ELSIF", "ELSEIF", "WHEN"):
                condition, rest = upto(after, "THEN")
                stack[-1].branches.append((condition, []))
            elif word == "CASE":
                selector, rest = upto(after, "WHEN")
                push(PlpgsqlNode("case", condition=selector))
                rest = "WHEN " + rest
            elif word == "ELSE":
                stack[-1].branches.append(("true", []))
                rest = after
            elif word == "EXCEPTION":
                stack[-1].kind = "handled block"
                rest = after
            elif word == "END":
                if len(stack) == 1:
                    raise ValueError("unbalanced END")
                stack.pop()
                break
            else:
                push(PlpgsqlNode("statement", rest))
                break
    if len(stack) != 1:
        raise ValueError(f"unclosed {stack[-1].kind}")
    return declarations, root.branches[0][1]


def do_block_body(stmt: str) -> tuple[str, int]:
    """The body of a DO statement and its offset. Raises ValueError unless it is a plain PL/pgSQL block."""
    language = r"""LANGUAGE\s*(?:plpgsql\b|"plpgsql"|'plpgsql')"""
    prefix = re.match(rf"DO\b\s*({language})?\s*", stmt, re.I)
    literal = LITERAL_RE.match(stmt, prefix.end()) if prefix else None
    if not prefix or not literal or literal.group().startswith('"'):
        raise ValueError("it is not a plain PL/pgSQL block")
    suffix = stmt[literal.end() :].strip()
    body = literal_text(literal.group())
    if body is None or (suffix and (prefix.group(1) or not re.fullmatch(language, suffix, re.I))):
        raise ValueError("it is not a plain PL/pgSQL block")
    return body, literal.start()


def plpgsql_loop_targets(header: str) -> list[str]:
    targets = re.match(r"FOR(?:EACH)?\s+(.+?)\s+(?:SLICE\s+\d+\s+)?IN\b", header, re.I | re.S)
    return [bare(m.group()) for m in re.finditer(IDENT, targets.group(1))] if targets else []


def plpgsql_literal_rows(
    header: str,
    variables: dict[str, str],
    assigned: set[str],
    schema: str,
) -> list[dict[str, str]] | None:
    """Rows of `FOR a, b IN VALUES (...), (...)` as variable bindings, or None for any other loop."""
    values = re.match(r"FOR\s+.+?\s+IN\s+VALUES\b(.*)$", header, re.I | re.S)
    if not values:
        return None
    targets = plpgsql_loop_targets(header)
    rows: list[dict[str, str]] = []
    for raw_row in split_top_level_commas(values.group(1)):
        if not raw_row.startswith("("):
            return None
        inner, end = extract_balanced_parens(raw_row, 0)
        cells = split_top_level_commas(inner)
        if end != len(raw_row) or len(cells) != len(targets):
            return None
        rows.append({
            target: UNKNOWN_TEXT if target in assigned else eval_text(cell, variables, schema)
            for target, cell in zip(targets, cells)
        })
    return rows


def plpgsql_collect_assigned(nodes: Sequence[PlpgsqlNode]) -> set[str]:
    """Collect every variable the body can assign, so that only true constants are trusted."""
    assigned: set[str] = set()

    def walk(children: Sequence[PlpgsqlNode]) -> None:
        for node in children:
            text = mask_string_literals(node.text)
            if assign := ASSIGN_TARGET_RE.match(text):
                assigned.update(bare(m.group()) for m in re.finditer(IDENT, assign.group(1)))
            for into in INTO_TARGET_RE.finditer(text):
                assigned.update(bare(m.group()) for m in re.finditer(IDENT, into.group(1)))
            if diag := re.match(r"^\s*(?:GET|FETCH)\b(.*)", text, re.I | re.S):
                assigned.update(bare(m.group()) for m in re.finditer(IDENT, diag.group(1)))
            if node.kind == "loop" and plpgsql_literal_rows(node.text, {}, set(), "public") is None:
                assigned.update(plpgsql_loop_targets(node.text))
            for _, nested in node.branches:
                walk(nested)

    walk(nodes)
    return assigned


def plpgsql_constants(
    declarations: Sequence[str],
    assigned: set[str],
    schema: str,
    *,
    typed_unknowns: bool = False,
) -> dict[str, str]:
    variables: dict[str, str] = {}
    for declaration in declarations:
        name = re.match(rf"\s*({IDENT})", declaration)
        default = re.search(r":=|=|\bDEFAULT\b", mask_nested(declaration), re.I)
        if not name:
            continue
        key = bare(name.group(1))
        if default is not None and key not in assigned and key not in variables:
            variants = _eval_text_variants(
                declaration[default.end() :],
                variables,
                schema,
                allow_case_branches=False,
                typed_unknowns=typed_unknowns,
            )
            variables[key] = variants[0]
        else:
            variables[key] = UNKNOWN_TEXT
    return variables


def _execute_parts(text: str) -> tuple[str, str]:
    expression = text[len("EXECUTE") :].strip()
    clause = _first_top_level(expression, "(?:USING|INTO)")
    if clause:
        return expression[: clause.start()].strip(), expression[clause.start() :]
    return expression, ""


def plpgsql_executed_expr(text: str) -> str:
    return _execute_parts(text)[0]


def bare(name: str) -> str:
    raw = name.split(".")[-1].strip()
    if raw.startswith('"') and raw.endswith('"'):
        return raw[1:-1].replace('""', '"').lower()
    return raw.lower()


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


def _has_unknown_inside_token(sql: str) -> bool:
    pos = 0
    while token := LITERAL_OR_COMMENT_RE.search(sql, pos):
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
        text = sql[token.start() : pos]
        if UNKNOWN_IDENT in text or UNKNOWN_LITERAL in text:
            return True
    return False


def _empty_string_literals(sql: str) -> str:
    return LITERAL_RE.sub(lambda m: m.group() if m.group().startswith('"') else "''", sql).replace(
        UNKNOWN_LITERAL, "''"
    )


def _record_target(found: list[Finding], kind: str, name: str, label: str, *, strict: bool = True) -> None:
    if UNKNOWN_IDENT in name or UNKNOWN_LITERAL in name:
        if strict:
            found.append(("unreadable", label))
    else:
        found.append((kind, name))


def _alter_table_findings(statement: str, label: str, *, strict: bool = True) -> list[Finding]:
    found: list[Finding] = []
    alter = ALTER_TABLE.match(_empty_string_literals(statement))
    if not alter:
        return found
    table = bare(alter.group(1))
    for clause in split_clauses(alter.group(2)):
        clause_handled = False
        if RENAME_TABLE.match(clause):
            clause_handled = True
            _record_target(found, "drop", table, label, strict=strict)
        for pattern in (DROP_COLUMN, RENAME_COLUMN, TIGHTEN_COLUMN):
            column = pattern.search(clause)
            if column:
                clause_handled = True
                _record_target(found, "drop", bare(column.group(1)), label, strict=strict)
        add = ADD_COLUMN.search(clause)
        if add:
            clause_handled = True
            col_name = bare(add.group(1))
            rest = add.group(2)
            serial = re.match(r"\s*(?:BIG|SMALL)?SERIAL\b", rest, re.I)
            if re.search(r"\bNOT\s+NULL\b", rest, re.I) and not serial and not re.search(
                r"\b(?:DEFAULT|GENERATED|IDENTITY)\b", rest, re.I
            ):
                _record_target(found, "not-null", col_name, label, strict=strict)
            elif strict and UNKNOWN_IDENT in rest:
                found.append(("unreadable", label))
        if strict and not clause_handled and UNKNOWN_IDENT in clause and not SAFE_ALTER_TABLE_CLAUSE_RE.match(clause):
            found.append(("unreadable", label))
    return found


def _extract_concat_expr(text: str, masked: str, concat_pos: int) -> tuple[str, int]:
    depth = 0
    start = 0
    for idx in range(concat_pos - 1, -1, -1):
        ch = masked[idx]
        if ch in ")]":
            depth += 1
        elif ch in "([":
            if depth == 0:
                start = idx + 1
                break
            depth -= 1
        elif depth == 0 and ch in ",;=":
            start = idx + 1
            break
    left_masked = mask_case_and_nested(text[start:concat_pos])
    last_stop = None
    for match in CONCAT_STOP_LEFT_RE.finditer(left_masked):
        last_stop = match
    if last_stop:
        start += last_stop.end()
    depth = 0
    end = len(text)
    for idx in range(concat_pos + 2, len(text)):
        ch = masked[idx]
        if ch in "([":
            depth += 1
        elif ch in ")]":
            if depth == 0:
                end = idx
                break
            depth -= 1
        elif depth == 0 and ch in ",;":
            end = idx
            break
    right_masked = mask_case_and_nested(text[concat_pos + 2 : end])
    if stop := CONCAT_STOP_RIGHT_RE.search(right_masked):
        end = concat_pos + 2 + stop.start()
    return text[start:end].strip(), end


def _scan_embedded_strings(
    text: str,
    pending: PendingQueue,
    *,
    env: dict[str, str] | None = None,
    schema: str = "public",
) -> None:
    resolved_env: dict[str, str] = env or {}
    for literal in LITERAL_RE.finditer(text):
        if literal.group().startswith('"'):
            continue
        decoded = literal_text(literal.group())
        if decoded:
            pending.append((decoded, False))
    for joined in ADJACENT_STRINGS_RE.finditer(text):
        raw_pieces = [literal_text(m.group()) for m in LITERAL_RE.finditer(joined.group())]
        pieces: list[str] = []
        valid = bool(raw_pieces)
        for piece in raw_pieces:
            if piece is None:
                valid = False
                break
            pieces.append(piece)
        if valid:
            pending.append(("".join(pieces), False))

    def queue_variants(expr: str) -> None:
        for variant in eval_text_variants(expr, resolved_env, schema, typed_unknowns=True):
            # Preserve the surrounding SQL even when a value or table name is dynamic.
            pending.append((variant.replace(UNKNOWN_TEXT, f"\n{UNKNOWN_IDENT}\n"), False))

    masked = mask_literals(text)
    for call in EMBEDDED_CALL_RE.finditer(masked):
        _, end = extract_balanced_parens(text, call.end() - 1)
        queue_variants(text[call.start() : end])
    pos = 0
    while (concat_pos := masked.find("||", pos)) != -1:
        expr, end = _extract_concat_expr(text, masked, concat_pos)
        pos = max(end, concat_pos + 2)
        if expr:
            queue_variants(expr)


def _check_execute(
    statement: str,
    env: dict[str, str],
    seen: set[SeenKey],
    pending: PendingQueue,
    schema: str,
) -> list[Finding]:
    exec_label = shorten(statement)
    expr, clauses = _execute_parts(statement)
    if clauses:
        _scan_embedded_strings(clauses, pending, env=env, schema=schema)
    found: list[Finding] = []
    variants = eval_text_variants(expr, env, schema, typed_unknowns=True)
    parts = [expr]
    if all(UNKNOWN_TEXT not in text for text in variants):
        parts = _split_at(expr, mask_case_and_nested(expr), r"\|\|")
    for part in parts:
        # A literal fragment can be a comment or an incomplete clause in the joined SQL.
        # Calls inside a fragment still run, even if their result is never used.
        if len(parts) > 1 and (
            LITERAL_RE.fullmatch(part) or re.fullmatch(rf"concat\(\s*{SINGLE_QUOTED_STR}\s*\)", part, re.I | re.S)
        ):
            continue
        _scan_embedded_strings(part, pending, env=env, schema=schema)
    for text in variants:
        if UNKNOWN_TEXT in text or _has_unknown_inside_token(text):
            found.append(("unreadable", exec_label))
            filled = text.replace(UNKNOWN_TEXT, f"\n{UNKNOWN_IDENT}\n")
            pending.append((filled, False))
            continue
        for inner in split_top_level_statements(text):
            found.extend(
                _statement_findings(inner, seen, pending, from_execute=True, source_label=exec_label, strict=True)
            )
    return found


def _fallback_plpgsql_statements(body: str) -> list[str]:
    out: list[str] = []
    for raw in split_top_level_statements(body):
        rest = raw
        while rest:
            rest = BLOCK_LABEL_RE.sub("", rest)
            kw = PLPGSQL_KEYWORD_RE.match(rest)
            if not kw:
                break
            word = kw.group().upper()
            after = rest[len(word) :].lstrip()
            if word in ("BEGIN", "DECLARE", "ELSE", "EXCEPTION"):
                rest = after
            elif word in ("IF", "ELSIF", "ELSEIF", "WHEN"):
                then_m = _first_top_level(after, "THEN")
                if not then_m:
                    break
                rest = after[then_m.end() :].lstrip()
            elif word == "CASE":
                when_m = _first_top_level(after, "WHEN")
                if not when_m:
                    break
                rest = after[when_m.start() :].lstrip()
            elif word in ("FOR", "FOREACH", "WHILE", "LOOP"):
                loop_m = _first_top_level(rest, "LOOP")
                if not loop_m:
                    break
                rest = rest[loop_m.end() :].lstrip()
            else:
                rest = ""
        if rest:
            out.append(rest)
    return out


def _plpgsql_findings(
    body: str,
    seen: set[SeenKey],
    pending: PendingQueue,
    *,
    label: str,
    schema: str = "public",
) -> list[Finding]:
    key: SeenKey = ("plpgsql", body)
    if key in seen:
        return []
    seen.add(key)
    try:
        declarations, nodes = parse_plpgsql(body)
    except ValueError:
        found: list[Finding] = [("unreadable", label)]
        for stmt in _fallback_plpgsql_statements(body):
            if re.match(r"EXECUTE\b", stmt, re.I):
                found.extend(_check_execute(stmt, {}, seen, pending, schema))
            elif open_exec := re.match(r"OPEN\s+.+?\s+FOR\s+(EXECUTE\b.*)$", stmt, re.I | re.S):
                found.extend(_check_execute(open_exec.group(1), {}, seen, pending, schema))
            elif ret_exec := re.match(r"RETURN\s+QUERY\s+(EXECUTE\b.*)$", stmt, re.I | re.S):
                found.extend(_check_execute(ret_exec.group(1), {}, seen, pending, schema))
            else:
                pending.append((stmt, False))
        return found
    assigned = plpgsql_collect_assigned(nodes)
    variables = plpgsql_constants(declarations, assigned, schema, typed_unknowns=True)
    found = []
    for declaration in declarations:
        _scan_embedded_strings(declaration, pending, env=variables, schema=schema)

    def walk(children: Sequence[PlpgsqlNode], env: dict[str, str]) -> None:
        for node in children:
            if node.kind == "statement":
                if re.match(r"EXECUTE\b", node.text, re.I):
                    found.extend(_check_execute(node.text, env, seen, pending, schema))
                elif open_exec := re.match(r"OPEN\s+.+?\s+FOR\s+(EXECUTE\b.*)$", node.text, re.I | re.S):
                    found.extend(_check_execute(open_exec.group(1), env, seen, pending, schema))
                elif ret_exec := re.match(r"RETURN\s+QUERY\s+(EXECUTE\b.*)$", node.text, re.I | re.S):
                    found.extend(_check_execute(ret_exec.group(1), env, seen, pending, schema))
                else:
                    found.extend(_statement_findings(node.text, seen, pending, strict=True, env=env, schema=schema))
            elif node.kind == "loop":
                dyn_loop = re.match(r"FOR\s+.+?\s+IN\s+(EXECUTE\b.*)$", node.text, re.I | re.S)
                if dyn_loop:
                    found.extend(_check_execute(dyn_loop.group(1), env, seen, pending, schema))
                else:
                    _scan_embedded_strings(node.text, pending, env=env, schema=schema)
                rows = plpgsql_literal_rows(node.text, env, assigned, schema)
                if rows is None:
                    walk(node.branches[0][1], env)
                else:
                    for row in rows:
                        walk(node.branches[0][1], {**env, **row})
            else:
                for condition, nested in node.branches:
                    if condition:
                        _scan_embedded_strings(condition, pending, env=env, schema=schema)
                    walk(nested, env)

    walk(nodes, variables)
    return found


def _do_findings(statement: str, seen: set[SeenKey], pending: PendingQueue, *, schema: str = "public") -> list[Finding]:
    label = shorten(statement)
    try:
        body, _ = do_block_body(statement)
    except ValueError:
        return [("unreadable", label)]
    return _plpgsql_findings(body, seen, pending, label=label, schema=schema)


def _create_routine_findings(
    statement: str,
    seen: set[SeenKey],
    pending: PendingQueue,
    *,
    label: str,
    strict: bool = True,
    schema: str = "public",
) -> list[Finding]:
    masked = mask_nested(statement)
    args_start = masked.find("(")
    if args_start >= 0:
        args, _ = extract_balanced_parens(statement, args_start)
        _scan_embedded_strings(args, pending, schema=schema)

    atomic = re.search(r"\bBEGIN\s+ATOMIC\b", masked, re.I)
    if atomic:
        body = re.sub(r"\bEND\s*$", "", statement[atomic.end() :], flags=re.I)
        pending.append((body, strict))
        return []

    lang = ""
    for lang_kw in re.finditer(r"\bLANGUAGE\b", masked, re.I):
        value = statement[lang_kw.end() :].lstrip()
        if literal := LITERAL_RE.match(value):
            token = literal.group()
            lang = token[1:-1].lower() if token.startswith('"') else (literal_text(token) or "").lower()
            break
        if name := re.match(IDENT, value):
            lang = name.group().lower()
            break

    body: str | None = None
    for as_kw in re.finditer(r"\bAS\b\s*", masked, re.I):
        start = as_kw.end()
        unicode_body = statement[start : start + 2].lower() == "u&"
        if unicode_body:
            start += 2
        lit = ADJACENT_STRINGS_RE.match(statement, start) or LITERAL_RE.match(statement, start)
        if lit and not lit.group().startswith('"'):
            body = eval_text(lit.group(), {}, schema)
            if UNKNOWN_TEXT in body:
                return [("unreadable", label)]
            if unicode_body and ("\\" in body or re.match(r"\s*UESCAPE\b", statement[lit.end() :], re.I)):
                return [("unreadable", label)]
            break
    if body is None:
        _scan_embedded_strings(statement, pending, schema=schema)
        if re.search(r"\bAS\b", masked):
            return [("unreadable", label)]
        return []
    if lang == "plpgsql":
        return _plpgsql_findings(body, seen, pending, label=label, schema=schema)
    if lang in ("sql", ""):
        pending.append((body, strict))
        return []
    if lang in ("c", "internal"):
        return []
    found: list[Finding] = [("unreadable", label)]
    pending.append((body, False))
    return found


def _statement_findings(
    statement: str,
    seen: set[SeenKey],
    pending: PendingQueue,
    *,
    from_execute: bool = False,
    source_label: str = "",
    strict: bool = True,
    env: dict[str, str] | None = None,
    schema: str = "public",
) -> list[Finding]:
    if not statement.strip():
        return []
    label = source_label or shorten(statement)
    if re.match(r"^\s*DO\b", statement, re.I) and (
        strict or LITERAL_RE.search(statement) or re.match(r"DO\s+LANGUAGE\b", statement, re.I)
    ):
        return _do_findings(statement, seen, pending, schema=schema)
    if CREATE_ROUTINE.match(statement):
        return _create_routine_findings(statement, seen, pending, label=label, strict=strict, schema=schema)
    if re.match(r"^\s*DROP\b", statement, re.I):
        found: list[Finding] = []
        matched = False
        for pattern in (DROP_TABLE, DROP_VIEW, DROP_TYPE):
            match = pattern.match(statement)
            if match:
                matched = True
                for item in split_top_level_commas(match.group(1).strip()):
                    _record_target(found, "drop", bare(item), label, strict=strict)
        func_match = DROP_FUNCTION.match(statement)
        if func_match:
            matched = True
            for item in split_clauses(func_match.group(1)):
                named = FUNC_ITEM.match(item)
                if named:
                    _record_target(found, "drop", bare(named.group(1)), label, strict=strict)
        if strict and not matched and from_execute and (UNKNOWN_IDENT in statement or UNKNOWN_LITERAL in statement):
            if not SAFE_DROP_KIND_RE.match(statement):
                found.append(("unreadable", label))
        return found
    if re.match(r"^\s*ALTER\b", statement, re.I):
        _scan_embedded_strings(statement, pending, env=env, schema=schema)
        if re.match(r"^\s*ALTER\s+TABLE\b", statement, re.I):
            return _alter_table_findings(statement, label, strict=strict)
        found = []
        matched = False
        if match := ALTER_VIEW_RENAME.match(statement):
            matched = True
            _record_target(found, "drop", bare(match.group(3) or match.group(1)), label, strict=strict)
        elif match := ALTER_FUNCTION_RENAME.match(statement):
            matched = True
            _record_target(found, "drop", bare(match.group(1)), label, strict=strict)
        elif match := ALTER_TYPE_RENAME.match(statement):
            if match.group(2) is None:
                matched = True
                _record_target(found, "drop", bare(match.group(1)), label, strict=strict)
            else:
                rest = match.group(3).lstrip()
                if rest.startswith(UNKNOWN_LITERAL) and re.match(r"\s+TO\b", rest[len(UNKNOWN_LITERAL) :], re.I):
                    matched = True
                    if strict:
                        found.append(("unreadable", label))
                elif (
                    (lit := LITERAL_RE.match(rest))
                    and not lit.group().startswith('"')
                    and re.match(r"\s+TO\b", rest[lit.end() :], re.I)
                ):
                    matched = True
                    decoded_val = literal_text(lit.group())
                    if decoded_val is None:
                        if strict:
                            found.append(("unreadable", label))
                    else:
                        _record_target(found, "drop", decoded_val.lower(), label, strict=strict)
        if strict and not matched and from_execute and (UNKNOWN_IDENT in statement or UNKNOWN_LITERAL in statement):
            if not SAFE_ALTER_KIND_RE.match(statement) and not SAFE_ALTER_OTHER_ACTION_RE.match(statement):
                found.append(("unreadable", label))
        return found
    if strict and from_execute and not SAFE_EXECUTE_VERB_RE.match(statement):
        return [("unreadable", label)]
    _scan_embedded_strings(statement, pending, env=env, schema=schema)
    return []


def findings(sql: str) -> list[Finding]:
    seen: set[SeenKey] = set()
    found: list[Finding] = []
    pending: PendingQueue = deque([(sql, True)])
    while pending:
        text, is_strict = pending.popleft()
        key: SeenKey = ("sql", is_strict, text)
        if key in seen:
            continue
        seen.add(key)
        if not is_strict:
            block = BLOCK_LABEL_RE.sub("", strip_sql_comments(text).lstrip())
            if re.match(r"(?:BEGIN(?!\s+(?:TRANSACTION|WORK)\b)|DECLARE)\s+[^;\s]", block, re.I) and ";" in block:
                found.extend(_plpgsql_findings(text, seen, pending, label=shorten(text)))
                continue
        for statement in split_top_level_statements(text):
            found.extend(_statement_findings(statement, seen, pending, strict=is_strict))
    return list(dict.fromkeys(found))


def _existing_source_paths(base: str, cwd: Path | str | None = None) -> list[str]:
    out = git("ls-tree", "--name-only", base, "--", *SOURCE_PATHS, cwd=cwd, check=False)
    present: list[str] = []
    found_roots = {line.strip() for line in out.splitlines() if line.strip()}
    for path in SOURCE_PATHS:
        if path in found_roots or any(p == path or p.startswith(path + "/") for p in found_roots):
            present.append(path)
    return present or list(SOURCE_PATHS)


def used_in_base(
    base: str,
    name: str,
    *,
    cwd: Path | str | None = None,
    source_paths: Sequence[str] | None = None,
) -> bool:
    paths = source_paths if source_paths is not None else _existing_source_paths(base, cwd=cwd)
    cmd = [
        "git",
        *(["-C", str(cwd)] if cwd is not None else []),
        "grep", "-l", "-i", "-w", "-F", "-e", name, base, "--",
        *paths,
        *(f":(exclude){d}" for d in MIGRATION_DIRS),
    ]
    out = subprocess.run(cmd, check=False, capture_output=True, text=True, timeout=GIT_TIMEOUT_SECONDS)
    if out.returncode > 1:  # 1 is "not found". Anything else is a search that did not run.
        out.check_returncode()
    return bool(out.stdout.strip())


def changed_migrations(base: str, *, cwd: Path | str | None = None) -> list[str]:
    names = git("diff", "--name-only", "--diff-filter=AMR", f"{base}...HEAD", "--", *MIGRATION_DIRS, cwd=cwd)
    return [n for n in names.splitlines() if n.endswith(".sql")]


def check_files(
    git_root: Path | str,
    base: str,
    paths: Iterable[str],
    *,
    root: Path | str | None = None,
) -> list[str]:
    file_root = Path(root) if root is not None else Path(git_root)
    source_paths = _existing_source_paths(base, cwd=git_root)
    problems: list[str] = []
    for path in paths:
        sql = (file_root / path).read_text(encoding="utf-8")
        acknowledged = {bare(m.group(1)) for m in ACK.finditer(sql)}
        for kind, name in findings(sql):
            if kind == "not-null":
                problems.append(
                    f"{path}: [production-read-incompatible] new NOT NULL column {name!r} has no DEFAULT; "
                    "add it nullable or with a default, backfill, then tighten in a later release"
                )
            elif kind == "unreadable":
                problems.append(
                    f"{path}: [production-read-incompatible] cannot verify rollback safety of dynamic SQL ({name}); "
                    "write plain SQL or use format() with %I/%L and constant text so the check can read it"
                )
            elif name not in acknowledged and used_in_base(base, name, cwd=git_root, source_paths=source_paths):
                problems.append(
                    f"{path}: [production-read-incompatible] drops, renames or tightens {name!r}, which the live release still uses; "
                    "release the code change first, then drop it in a later release "
                    "(or add `-- rollback-safe-drop: " + name + "` if the name only matches unrelated code)"
                )
    return problems


def main(argv: Sequence[str] | None = None) -> int:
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
