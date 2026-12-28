#!/usr/bin/env python3
"""Lint new and changed SQL migrations and contract SQL files.

Runs pinned squawk (.squawk.toml) plus repo-specific checks:
1. Changed or deleted contract/schema SQL files whose final definitions migrations do not provably produce (#3581).
2. Non-concurrent CREATE INDEX on existing large tables and SQLx `-- no-transaction` constraints.
3. Volatile defaults (including nested calls), SERIAL/IDENTITY, and stored generated columns on existing large tables.
4. Changes that the live release cannot read (via check_migration_rollback_safe).
"""

import argparse
from collections import Counter
import hashlib
import os
from pathlib import Path, PurePosixPath
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from typing import NamedTuple

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))
import check_migration_rollback_safe as rollback_safe  # noqa: E402
import script_intake as intake  # noqa: E402

ROOT = SCRIPT_DIR.parent
SQUAWK_VERSION = "2.69.0"
SQUAWK_RELEASES = {
    ("linux", "x86_64"): (
        "squawk-linux-x64",
        "9af8b2b54135ab236389122bce6c9edc40a8db4347e77d19079f19dcceddc737",
    ),
    ("linux", "aarch64"): (
        "squawk-linux-arm64",
        "62ff9bc40a77a10b0a5b3784e81dbeca6b1c4225acf707791006a1d1feb59183",
    ),
    ("darwin", "x86_64"): (
        "squawk-darwin-x64",
        "69de36b42e05363cab5933b98bfb7e3a59038b6a3677c97e2abe10d82928d444",
    ),
    ("darwin", "arm64"): (
        "squawk-darwin-arm64",
        "209158e42765fb6b2aeb5afff7ddd012f7a03d6bca06f0339204af87c45b5a52",
    ),
}

GIT_TIMEOUT_SECONDS = 30
SQUAWK_TIMEOUT_SECONDS = 30
DOWNLOAD_TIMEOUT_SECONDS = 75

MIGRATION_PATH = re.compile(r"^crates/[^/]+/migrations/([0-9]{4})_[a-z][a-z0-9_]*\.sql$")
CHAIN_ORDER = ("cutover", "store")

# Busy or append-only tables where a blocking index build or full-table rewrite stalls live traffic.
LARGE_TABLES = frozenset({
    "automod_processed_messages",
    "backfill_history_counts",
    "backfill_history_messages",
    "backfill_metadata_daily_counts",
    "community_facts",
    "event_store",
    "event_voice_presence",
    "event_voice_sessions",
    "events",
    "internal_action_log",
    "internal_discord_events",
    "invite_clicks",
    "invite_snapshots",
    "member_levels",
    "member_ranks",
    "member_season_xp",
    "members",
    "moderation_audit",
    "moderation_warnings",
    "music_favorites",
    "music_play_history",
    "music_playlist_items",
    "operational_audit_log",
    "rollback_journal",
    "steam_member_games",
    "ticket_transcripts",
    "tickets",
    "xp_awards",
})

# Contract SQL files that deploys never run on existing databases (#3581).
WATCHED_CONTRACT_SQL = frozenset({
    "sql/web_v1.sql",
    "crates/store/sql/web_v1.sql",
})

# Operator role plans, read-only checks, one-off release receipts, and backouts
# under sql/ that are intentionally outside the migration chain.
EXEMPT_SQL_FILES = frozenset({
    "sql/attendance_0475_readback.sql",
    "sql/database_role_matrix.sql",
    "sql/database_roles.sql",
    "sql/release_schema_0482_matrix.sql",
    "sql/release_schema_0502_grants.sql",
    "sql/release_schema_0502_matrix.sql",
    "sql/release_schema_inverse.sql",
    "sql/steam_activity_rollup.sql",
    "sql/ticket_transcript_preflight.sql",
    "sql/verify_database_roles.sql",
    "sql/verify_read_only_login.sql",
    "sql/verify_runtime_login.sql",
    "sql/verify_send_admission_login.sql",
    "sql/voice_heat_staging_backout.sql",
})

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
BLANK = "\x01"

CREATE_TABLE_RE = re.compile(
    rf"\bCREATE\s+(?:UNLOGGED\s+|TEMP(?:ORARY)?\s+)?TABLE\s+(IF\s+NOT\s+EXISTS\s+)?({QUALIFIED})(?=\s|\(|$)",
    re.I,
)
CREATE_VIEW_PREFIX_RE = re.compile(
    rf"CREATE\s+(OR\s+REPLACE\s+)?(TEMP(?:ORARY)?\s+)?(MATERIALIZED\s+VIEW|VIEW)\s+"
    rf"(IF\s+NOT\s+EXISTS\s+)?({QUALIFIED})",
    re.I,
)
CREATE_FUNC_PREFIX_RE = re.compile(
    rf"^\s*CREATE\s+(OR\s+REPLACE\s+)?(FUNCTION|PROCEDURE)\s+({QUALIFIED})\s*\(",
    re.I,
)
CREATE_INDEX_PREFIX_RE = re.compile(
    rf"\bCREATE\s+(UNIQUE\s+)?INDEX\s+(CONCURRENTLY\s+)?(IF\s+NOT\s+EXISTS\s+)?"
    rf"(?:(?!ON\b)({IDENT})\s+)?ON\s+(?:ONLY\s+)?({QUALIFIED})"
    rf"(?:\s+USING\s+({IDENT}))?\s*\(",
    re.I,
)
CREATE_INDEX_RE = re.compile(
    rf"\bCREATE\s+(?:UNIQUE\s+)?INDEX\s+(CONCURRENTLY\s+)?(IF\s+NOT\s+EXISTS\s+)?"
    rf"(?:(?!ON\b)({IDENT})\s+)?ON\s+(?:ONLY\s+)?({QUALIFIED})(?=\s|\(|$)",
    re.I,
)
ALTER_INDEX_RENAME_RE = re.compile(
    rf"\bALTER\s+INDEX\s+(?:IF\s+EXISTS\s+)?({QUALIFIED})\s+RENAME\s+TO\s+({IDENT})\b",
    re.I,
)
CONCURRENT_DDL_RE = re.compile(
    r"\b(?:CREATE\s+(?:UNIQUE\s+)?INDEX|DROP\s+INDEX|REINDEX\s+(?:INDEX|TABLE|SCHEMA|DATABASE|SYSTEM))\s+CONCURRENTLY\b",
    re.I,
)
CREATE_OTHER_RE = re.compile(
    rf"CREATE\s+(?:OR\s+REPLACE\s+)?(TRIGGER|TYPE)\s+({QUALIFIED})(?=\s|\(|$)",
    re.I,
)
ALTER_OTHER_RE = re.compile(rf"ALTER\s+(TRIGGER|TYPE)\s+({QUALIFIED})(?=\s|$)", re.I)
ALTER_RELATION_RE = re.compile(
    rf"ALTER\s+(TABLE|VIEW|MATERIALIZED\s+VIEW)\s+(?:IF\s+EXISTS\s+)?(?:ONLY\s+)?({QUALIFIED})\s+(.*)$",
    re.I | re.S,
)
DROP_OBJECT_RE = re.compile(
    r"\bDROP\s+(MATERIALIZED\s+VIEW|VIEW|TABLE|FUNCTION|PROCEDURE|TRIGGER|TYPE|INDEX|SCHEMA)\s+"
    r"(?:CONCURRENTLY\s+)?(?:IF\s+EXISTS\s+)?(.*)",
    re.I | re.S,
)
ALTER_TABLE_STMT_RE = re.compile(
    rf"\bALTER\s+TABLE\s+(?:IF\s+EXISTS\s+)?(?:ONLY\s+)?({QUALIFIED})\s+(.*)",
    re.I | re.S,
)
ADD_COLUMN_CLAUSE_RE = re.compile(
    rf"^\s*ADD\s+(?:COLUMN\s+)?(IF\s+NOT\s+EXISTS\s+)?(?!(?:CONSTRAINT|PRIMARY|UNIQUE|FOREIGN|CHECK|EXCLUDE)\b)({IDENT})\s+(.*)",
    re.I | re.S,
)
DROP_COLUMN_CLAUSE_RE = re.compile(
    rf"^\s*DROP\s+(?:COLUMN\s+)?(?:IF\s+EXISTS\s+)?(?!(?:CONSTRAINT)\b)({IDENT})\b",
    re.I,
)
ALTER_COLUMN_CLAUSE_RE = re.compile(
    rf"^\s*ALTER\s+(?:COLUMN\s+)?({IDENT})\s+(.*)",
    re.I | re.S,
)
RENAME_COLUMN_CLAUSE_RE = re.compile(
    rf"^\s*RENAME\s+(?:COLUMN\s+)?({IDENT})\s+TO\s+({IDENT})\b",
    re.I,
)
ADD_CONSTRAINT_CLAUSE_RE = re.compile(
    r"^\s*ADD\s+(?:CONSTRAINT\s+(" + IDENT + r")\s+)?(PRIMARY\s+KEY|UNIQUE|CHECK|FOREIGN\s+KEY)\b(.*)",
    re.I | re.S,
)
DROP_CONSTRAINT_CLAUSE_RE = re.compile(
    rf"^\s*DROP\s+CONSTRAINT\s+(?:IF\s+EXISTS\s+)?({IDENT})\b",
    re.I,
)
VALIDATE_CONSTRAINT_CLAUSE_RE = re.compile(
    rf"^\s*VALIDATE\s+CONSTRAINT\s+({IDENT})\b",
    re.I,
)
VOLATILE_FUNCS = (
    "(?:gen_random_uuid|uuidv[47]|uuid_generate_v[14](?:mc)?|random|clock_timestamp|timeofday"
    "|nextval|setval|txid_current|pg_current_xact_id)"
)
VOLATILE_FUNC_RE = re.compile(rf'(?:"{VOLATILE_FUNCS}"|\b{VOLATILE_FUNCS})\s*\(', re.I)
IDENTITY_RE = re.compile(r"\bGENERATED\s+(ALWAYS|BY\s+DEFAULT)\s+AS\s+IDENTITY\b", re.I)
SERIAL_TYPE_RE = re.compile(r"^\s*(?:SMALLSERIAL|SERIAL|BIGSERIAL|SERIAL[248])\b", re.I)
SEARCH_PATH_RE = re.compile(r"SET\s+(SESSION\s+|LOCAL\s+)?search_path\s*(?:=|\bTO\b)\s*(.+)$", re.I | re.S)
CONTRACT_UPDATE_RE = re.compile(rf"UPDATE\s+(?:ONLY\s+)?({QUALIFIED})\s+SET\s+(.*)$", re.I | re.S)
ACL_RE = re.compile(
    r"(GRANT|REVOKE)\s+(GRANT\s+OPTION\s+FOR\s+)?(.+?)\s+ON\s+"
    r"(?:(ALL\s+\w+\s+IN\s+SCHEMA|TABLE|SEQUENCE|FUNCTION|PROCEDURE|ROUTINE|SCHEMA|DATABASE|TYPE|DOMAIN|LANGUAGE)\s+)?"
    r"(.+?)\s+(?:TO|FROM)\s+(.+?)(\s+WITH\s.*|\s+GRANTED\s+BY\s.*|\s+CASCADE|\s+RESTRICT)?",
    re.I | re.S,
)
ALL_PRIVILEGES = {
    "table": ("select", "insert", "update", "delete", "truncate", "references", "trigger", "maintain"),
    "sequence": ("select", "update", "usage"),
    "function": ("execute",),
    "procedure": ("execute",),
    "routine": ("execute",),
    "schema": ("create", "usage"),
    "database": ("create", "connect", "temporary"),
    "type": ("usage",),
    "domain": ("usage",),
    "language": ("usage",),
}
COL_CONSTRAINT_BOUNDARY_RE = re.compile(
    r"\b(?:CONSTRAINT|NOT\s+NULL|NULL|DEFAULT|CHECK|PRIMARY\s+KEY|UNIQUE|REFERENCES|GENERATED\s+(?:ALWAYS|BY\s+DEFAULT))\b",
    re.I,
)
FUNC_CLAUSE_END = (
    r"(?=\s+(?:LANGUAGE|IMMUTABLE|STABLE|VOLATILE|NOT\s+LEAKPROOF|LEAKPROOF|STRICT|CALLED|RETURNS|RETURN|SECURITY"
    r"|EXTERNAL|PARALLEL|COST|ROWS|SUPPORT|SET|WINDOW|TRANSFORM|BEGIN\s+ATOMIC)\b|\s*$)"
)

VIEW_KINDS = ("view", "materialized view")
FUNCTION_KINDS = ("function", "procedure")
RELATION_KINDS = (*VIEW_KINDS, "table", "index")
CONTRACT_VERSION = ("contract_version", "", "")
UNKNOWN_PATH = ("?",)
UNKNOWN_TEXT = "\0"

# DDL that can change a tracked definition without naming it the way the fold expects.
OPAQUE_DDL = (
    r"(?:CREATE\s+(?:OR\s+REPLACE\s+)?(?:TEMP(?:ORARY)?\s+)?(?:RECURSIVE|RULE)|CREATE\s+SCHEMA\b.*\bCREATE"
    r"|ALTER\s+(?:SCHEMA|ROUTINE|EXTENSION)|DROP\s+(?:OWNED|ROUTINE|EXTENSION|RULE))\b"
)
SQL_VERB = (
    r"(?:SELECT|PERFORM|CALL|INSERT|UPDATE|DELETE|MERGE|WITH|CREATE|ALTER|DROP|GRANT|REVOKE|SET|RESET|LOCK"
    r"|TRUNCATE|COMMENT|ANALYZE|REFRESH|NOTIFY)\b"
)
# The statements squawk's kept rules look at. COMMIT and ROLLBACK end sqlx's transaction.
DDL_VERB = r"(?:ALTER|CREATE|DROP|TRUNCATE|REINDEX|COMMIT|ROLLBACK)\b"
UNRESOLVED_NAME = "unresolved"
PLPGSQL_KEYWORD_RE = re.compile(
    r"(?:DECLARE|BEGIN|IF|ELSIF|ELSEIF|ELSE|CASE|WHEN|FOREACH|FOR|WHILE|LOOP|EXCEPTION|END)\b", re.I
)

# Existence guards, matched against normalize_expr() output.
CATALOG = r"(?:pg_catalog\.)?"
GUARD_RELATION_RE = re.compile(
    rf"exists \(select(?: 1| \*)? from {CATALOG}pg_class (?:as )?(\w+) join {CATALOG}pg_namespace (?:as )?(\w+) "
    r"on (?:\2\.oid = \1\.relnamespace|\1\.relnamespace = \2\.oid) "
    r"where \2\.nspname = (?P<schema>.+?) and \1\.relname = (?P<name>.+)\)",
    re.S,
)
GUARD_SCHEMA_RE = re.compile(
    rf"exists \(select(?: 1| \*)? from {CATALOG}pg_namespace(?: (?:as )?\w+)? where (?:\w+\.)?nspname = (?P<catalog>.+)\)"
    rf"|{CATALOG}to_regnamespace\((?P<function>.+)\) is not null",
    re.S,
)


class LintError(RuntimeError):
    pass


class ViewSpec(NamedTuple):
    kind: str
    schema: str
    name: str
    col_list: str
    options: tuple
    search_path: tuple
    query_norm: str


class FunctionSpec(NamedTuple):
    args_norm: str
    returns_norm: str
    attrs_norm: tuple
    body_norm: str


class ColumnSpec(NamedTuple):
    name: str
    data_type: str
    not_null: bool
    default_expr: str
    generated_expr: str


class ConstraintSpec(NamedTuple):
    kind: str
    name: str
    expr: str

    def semantic_key(self):
        return (self.kind, self.expr)


class TableSpec(NamedTuple):
    schema: str
    name: str
    columns: dict
    constraints: list


class IndexSpec(NamedTuple):
    unique: bool
    name: str
    schema: str
    table: str
    method: str
    key_expr: str
    include_expr: str
    where_expr: str

    def signature(self):
        return (self.unique, self.schema, self.table, self.method, self.key_expr, self.include_expr, self.where_expr)

    def effective_name(self):
        if self.name:
            return self.name
        cols = re.findall(r"[a-z_][a-z0-9_]*", self.key_expr)
        col_part = "_".join(cols) if cols else "expr"
        return f"{self.table}_{col_part}_idx"[:63]

    def label(self):
        prefix = "UNIQUE " if self.unique else ""
        named = f"{self.name} " if self.name else ""
        qual = f"{self.schema}.{self.table}" if self.schema else self.table
        return f"{prefix}INDEX {named}ON {qual} ({self.key_expr})"


def split_qualified(identifier):
    parts = [p[1:-1] if p.startswith('"') else p.lower() for p in re.findall(IDENT, identifier)]
    if len(parts) >= 2:
        return parts[-2], parts[-1]
    return "", parts[0] if parts else ""


def bare_name(identifier):
    return split_qualified(identifier)[1]


def is_sqlx_no_transaction(sql):
    """Match sqlx-core's exact byte-0 `-- no-transaction` directive."""
    prefix = "-- no-transaction"
    if not sql.startswith(prefix):
        return False
    return len(sql) == len(prefix) or sql[len(prefix)] in (" ", "\t", "\r", "\n")


def git_blob_sha1(data):
    header = f"blob {len(data)}\0".encode("ascii")
    return hashlib.sha1(header + data).hexdigest()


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


def strip_string_literals_for_scan(sql):
    """Empty string literals for call scanning. Quoted identifiers stay: they can name a function."""
    return LITERAL_RE.sub(lambda m: m.group() if m.group().startswith('"') else "''", sql)


def mask_literals(sql):
    """Blank literals and quoted identifiers without moving any other character."""
    return LITERAL_RE.sub(lambda m: BLANK * len(m.group()), sql)


def mask_nested(sql):
    """mask_literals, and also blank everything inside (...) and [...]."""
    masked = mask_literals(sql)
    out = []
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


def normalize_sql(sql, *, lowercase_outside=False):
    """Collapse whitespace only outside SQL string literals, dollar-quotes, and quoted identifiers."""
    out = []
    pos = 0
    for literal in [*LITERAL_RE.finditer(sql), None]:
        plain = re.sub(r"\s+", " ", sql[pos : literal.start() if literal else len(sql)])
        out.append(plain.lower() if lowercase_outside else plain)
        if literal:
            out.append(literal.group())
            pos = literal.end()
    return "".join(out).strip()


def normalize_expr(expr):
    """Canonicalize SQL expression while preserving exact literal and quoted-identifier contents."""
    norm = normalize_sql(strip_sql_comments(expr).strip().rstrip(";"), lowercase_outside=True)
    out = []
    pos = 0
    for literal in [*LITERAL_RE.finditer(norm), None]:
        plain = norm[pos : literal.start() if literal else len(norm)]
        out.append(re.sub(r" (?=[,)])|(?<=\() ", "", plain))
        if literal:
            out.append(literal.group())
            pos = literal.end()
    return "".join(out).strip()


def strip_outer_parens(expr):
    s = expr.strip()
    while s.startswith("(") and s.endswith(")"):
        inner, end_pos = extract_balanced_parens(s, 0)
        if end_pos == len(s):
            s = inner.strip()
        else:
            break
    return s


def normalize_pg_type(raw_type):
    """Canonicalize PostgreSQL built-in type aliases while preserving quoted tokens and COLLATE."""
    t = normalize_expr(raw_type)
    t = re.sub(r"\bpg_catalog\s*\.\s*", "", t)
    replacements = [
        (r"\btimestamptz\b", "timestamp with time zone"),
        (r"\btimetz\b", "time with time zone"),
        (r"\bint8\b", "bigint"),
        (r"\bint4\b", "integer"),
        (r"\bint2\b", "smallint"),
        (r"\bint\b", "integer"),
        (r"\bbool\b", "boolean"),
        (r"\bfloat8\b", "double precision"),
        (r"\bfloat4\b", "real"),
        (r"\bvarchar\b", "character varying"),
        (r"\bdecimal\b", "numeric"),
        (r"\bserial8\b", "bigserial"),
        (r"\bserial4\b", "serial"),
        (r"\bserial2\b", "smallserial"),
    ]
    for pat, repl in replacements:
        t = re.sub(pat, repl, t)
    return normalize_expr(t)


def _split_at(text, masked, pattern):
    parts = []
    pos = 0
    for separator in re.finditer(pattern, masked, re.I):
        parts.append(text[pos : separator.start()].strip())
        pos = separator.end()
    parts.append(text[pos:].strip())
    return [p for p in parts if p]


def split_top_level_statements(sql):
    """Split comment-stripped SQL on semicolons outside quotes and dollar-quoted strings."""
    cleaned = strip_sql_comments(sql)
    return _split_at(cleaned, mask_literals(cleaned), ";")


def split_top_level_commas(text):
    return _split_at(text, mask_nested(text), ",")


def extract_balanced_parens(text, open_idx):
    """Given index of '(' in text, return (inner_text, index_after_close_paren)."""
    depth = 0
    for paren in re.compile(r"[()]").finditer(mask_literals(text), open_idx):
        depth += 1 if paren.group() == "(" else -1
        if depth == 0:
            return text[open_idx + 1 : paren.start()], paren.end()
    return text[open_idx + 1 :], len(text)


def _top_level_keyword_positions(text, pattern):
    """Return matches of pattern outside quotes, parentheses and square brackets."""
    return list(pattern.finditer(mask_nested(text)))


def _first_top_level(text, keyword):
    return re.search(rf"\b{keyword}\b", mask_nested(text), re.I)


def _column_constraint_positions(col_rest):
    """Top-level column constraint boundaries, ignoring SET NULL/SET DEFAULT/IS [NOT] NULL/DEFAULT NULL."""
    raw = _top_level_keyword_positions(col_rest, COL_CONSTRAINT_BOUNDARY_RE)
    filtered = []
    for m in raw:
        kw = " ".join(m.group(0).upper().split())
        prefix = col_rest[: m.start()].rstrip().upper()
        if kw in ("NULL", "NOT NULL") and (prefix.endswith(" SET") or prefix == "SET" or prefix.endswith(" IS") or prefix == "IS"):
            continue
        if kw == "NULL" and (prefix.endswith(" DEFAULT") or prefix == "DEFAULT"):
            continue
        if kw == "DEFAULT" and (prefix.endswith(" SET") or prefix == "SET"):
            continue
        filtered.append(m)
    return filtered


def extract_default_expr(col_rest):
    """Extract the full top-level DEFAULT expression from a column definition, preserving nested parens/commas."""
    positions = _column_constraint_positions(col_rest)
    for idx, match in enumerate(positions):
        if match.group(0).upper() == "DEFAULT":
            start = match.end()
            end = positions[idx + 1].start() if idx + 1 < len(positions) else len(col_rest)
            return col_rest[start:end].strip()
    return ""


def extract_generated_stored(col_rest):
    """Return canonical stored generated expression if GENERATED ALWAYS AS (...) STORED is present."""
    for m in re.finditer(r"\bGENERATED\s+ALWAYS\s+AS\s*\(", col_rest, re.I):
        inner, end_pos = extract_balanced_parens(col_rest, m.end() - 1)
        tail = col_rest[end_pos:].lstrip()
        if re.match(r"^STORED\b", tail, re.I):
            return normalize_expr(inner)
    return ""


def has_volatile_default_or_rewrite(col_rest):
    """Check whether an ADD COLUMN specification rewrites an existing large table under ACCESS EXCLUSIVE."""
    if SERIAL_TYPE_RE.match(col_rest):
        return True
    if IDENTITY_RE.search(col_rest):
        return True
    if extract_generated_stored(col_rest):
        return True
    default_expr = extract_default_expr(col_rest)
    if default_expr:
        unquoted = strip_string_literals_for_scan(default_expr)
        if VOLATILE_FUNC_RE.search(unquoted):
            return True
    return False


def _parse_view_options_str(inner):
    opts = []
    for part in split_top_level_commas(inner):
        if "=" in part:
            k, v = part.split("=", 1)
            opts.append((k.strip().strip('"').lower(), normalize_expr(v)))
        elif part.strip():
            opts.append((part.strip().strip('"').lower(), "true"))
    return tuple(sorted(opts))


def parse_create_view(stmt, default_schema="public", search_path=("public",)):
    """Return (ViewSpec, or_replace, if_not_exists), or None when stmt is not a plain CREATE VIEW."""
    match = CREATE_VIEW_PREFIX_RE.match(stmt)
    if not match:
        return None
    kind = " ".join(match.group(3).lower().split())
    schema, name = split_qualified(match.group(5))
    rest = stmt[match.end() :].lstrip()

    col_list = ""
    if rest.startswith("("):
        inner, end_p = extract_balanced_parens(rest, 0)
        col_list = normalize_expr(inner)
        rest = rest[end_p:].lstrip()

    options = ()
    with_m = re.match(r"^WITH\s*\(", rest, re.I)
    if with_m:
        inner, end_p = extract_balanced_parens(rest, with_m.end() - 1)
        options = _parse_view_options_str(inner)
        rest = rest[end_p:].lstrip()

    as_m = re.match(r"^AS\b", rest, re.I)
    if not as_m:
        return None
    spec = ViewSpec(
        kind=kind,
        schema="pg_temp" if match.group(2) else schema or default_schema,
        name=name,
        col_list=col_list,
        options=options,
        search_path=search_path,
        query_norm=normalize_expr(rest[as_m.end() :]),
    )
    return spec, bool(match.group(1)), bool(match.group(4))


def _function_arg_types(raw_args):
    """The argument types that identify a function. CREATE OR REPLACE with other types adds an overload."""
    types = []
    for arg in split_top_level_commas(raw_args):
        text = normalize_pg_type(arg)
        default = re.search(r"\s*(?:\bdefault\b|:?=)", mask_nested(text))
        text = re.sub(r"^(?:in|inout|variadic) ", "", text[: default.start()] if default else text)
        if text.startswith("out "):
            continue
        named = re.match(rf"{IDENT} (?=[a-z\"])", text)
        if named and not re.match(
            r"(?:timestamp|time) with|double precision|(?:national )?character varying|bit varying", text
        ):
            text = text[named.end() :]
        types.append(text)
    return ", ".join(types)


def parse_create_function(stmt, default_schema="public"):
    """Return (state key, FunctionSpec, or_replace), or None."""
    match = CREATE_FUNC_PREFIX_RE.match(stmt)
    if not match:
        return None
    kind = match.group(2).lower()
    schema, name = split_qualified(match.group(3))
    raw_args, pos = extract_balanced_parens(stmt, match.end() - 1)
    attrs_text = stmt[pos:].strip()

    body_norm = ""
    for as_m in _top_level_keyword_positions(attrs_text, re.compile(r"\bAS\s+", re.I)):
        literal = LITERAL_RE.match(attrs_text, as_m.end())
        if literal:
            body = unquote_literal(literal.group())
            body_norm = normalize_expr(literal.group() if body is None else body)
            attrs_text = attrs_text[: as_m.start()] + " " + attrs_text[literal.end() :]
            break

    attrs = set()

    def take(pattern, label):
        nonlocal attrs_text
        for found in re.finditer(pattern, attrs_text, re.I | re.S):
            attrs.add(f"{label}:{normalize_expr(found.group(1))}" if found.groups() else label)
        attrs_text = re.sub(pattern, " ", attrs_text, flags=re.I | re.S)

    take(r"\bRETURNS\s+NULL\s+ON\s+NULL\s+INPUT\b|\bSTRICT\b", "strict")
    returns_norm = ""
    ret_m = re.search(rf"\bRETURNS\s+(.*?){FUNC_CLAUSE_END}", attrs_text, re.I | re.S)
    if ret_m:
        returns_norm = normalize_pg_type(ret_m.group(1))
        attrs_text = attrs_text[: ret_m.start()] + " " + attrs_text[ret_m.end() :]
    take(rf"\bSET\s+(.*?){FUNC_CLAUSE_END}", "set")
    take(r"\bLANGUAGE\s+(\w+|'\w+')", "language")
    take(r"\b(IMMUTABLE|STABLE)\b", "volatility")
    take(r"\bSECURITY\s+(DEFINER)\b", "security")
    # Spelled-out defaults change nothing. Anything left is compared as written.
    defaults = r"\bVOLATILE\b|\bCALLED\s+ON\s+NULL\s+INPUT\b|\bSECURITY\s+INVOKER\b"
    attrs_text = re.sub(defaults, " ", attrs_text, flags=re.I)
    if attrs_text.strip():
        attrs.add(f"other:{normalize_expr(attrs_text)}")

    spec = FunctionSpec(
        args_norm=", ".join(normalize_pg_type(arg) for arg in split_top_level_commas(raw_args)),
        returns_norm=returns_norm,
        attrs_norm=tuple(sorted(attrs)),
        body_norm=body_norm,
    )
    key = (kind, schema or default_schema, f"{name}({_function_arg_types(raw_args)})")
    return key, spec, bool(match.group(1))


def _parse_fk_expr(local_cols, ref_clause):
    m = re.match(rf"^\s*({QUALIFIED})(?:\s*\(([^)]+)\))?(.*)$", ref_clause.strip(), re.I | re.S)
    if not m:
        return normalize_expr(f"{local_cols} references {ref_clause}")
    ref_schema, ref_table = split_qualified(m.group(1))
    ref_cols = normalize_expr(m.group(2)) if m.group(2) else ""
    tail = m.group(3) or ""
    on_del = ""
    dm = re.search(r"\bON\s+DELETE\s+(CASCADE|RESTRICT|NO\s+ACTION|SET\s+NULL|SET\s+DEFAULT)\b", tail, re.I)
    if dm:
        on_del = " ".join(dm.group(1).lower().split())
    on_upd = ""
    um = re.search(r"\bON\s+UPDATE\s+(CASCADE|RESTRICT|NO\s+ACTION|SET\s+NULL|SET\s+DEFAULT)\b", tail, re.I)
    if um:
        on_upd = " ".join(um.group(1).lower().split())
    return f"{local_cols}->{ref_schema or 'public'}.{ref_table}({ref_cols})|del={on_del}|upd={on_upd}"


def _next_auto_name(base, used):
    if base not in used:
        used.add(base)
        return base
    idx = 1
    while f"{base}{idx}" in used:
        idx += 1
    chosen = f"{base}{idx}"
    used.add(chosen)
    return chosen


def parse_column_def(col_name, rest, table_name, used_constraint_names):
    positions = _column_constraint_positions(rest)
    type_end = positions[0].start() if positions else len(rest)
    data_type = normalize_pg_type(rest[:type_end])
    not_null = False
    default_expr = ""
    generated_expr = ""
    constraints = []
    pending_name = ""

    i = 0
    while i < len(positions):
        m = positions[i]
        kw = " ".join(m.group(0).upper().split())
        seg_start = m.end()
        seg_end = positions[i + 1].start() if i + 1 < len(positions) else len(rest)
        seg = rest[seg_start:seg_end].strip()

        if kw == "CONSTRAINT":
            nm = re.match(rf"^({IDENT})\b", seg)
            if nm:
                pending_name = bare_name(nm.group(1))
        elif kw == "NOT NULL":
            not_null = True
            pending_name = ""
        elif kw == "NULL":
            not_null = False
            pending_name = ""
        elif kw == "DEFAULT":
            default_expr = normalize_expr(seg)
            pending_name = ""
        elif kw.startswith("GENERATED "):
            full_gen = kw + " " + seg
            stored = extract_generated_stored(full_gen)
            ident_m = IDENTITY_RE.search(full_gen)
            if stored:
                generated_expr = f"stored:{stored}"
            elif ident_m:
                generated_expr = f"identity:{' '.join(ident_m.group(1).lower().split())}"
            pending_name = ""
        elif kw == "PRIMARY KEY":
            not_null = True
            cname = pending_name or _next_auto_name(f"{table_name}_pkey", used_constraint_names)
            used_constraint_names.add(cname)
            constraints.append(ConstraintSpec("primary key", cname, col_name))
            pending_name = ""
        elif kw == "UNIQUE":
            cname = pending_name or _next_auto_name(f"{table_name}_{col_name}_key", used_constraint_names)
            used_constraint_names.add(cname)
            constraints.append(ConstraintSpec("unique", cname, col_name))
            pending_name = ""
        elif kw == "CHECK":
            open_p = seg.find("(")
            if open_p != -1:
                inner, _ = extract_balanced_parens(seg, open_p)
                expr = strip_outer_parens(normalize_expr(inner))
                cname = pending_name or _next_auto_name(f"{table_name}_{col_name}_check", used_constraint_names)
                used_constraint_names.add(cname)
                constraints.append(ConstraintSpec("check", cname, expr))
            pending_name = ""
        elif kw == "REFERENCES":
            cname = pending_name or _next_auto_name(f"{table_name}_{col_name}_fkey", used_constraint_names)
            used_constraint_names.add(cname)
            constraints.append(ConstraintSpec("foreign key", cname, _parse_fk_expr(col_name, seg)))
            pending_name = ""
        i += 1

    return ColumnSpec(col_name, data_type, not_null, default_expr, generated_expr), constraints


def parse_table_constraint(entry, table_name, used_constraint_names):
    text = entry.strip()
    cname = ""
    cm = re.match(rf"^CONSTRAINT\s+({IDENT})\s+(.*)$", text, re.I | re.S)
    if cm:
        cname = bare_name(cm.group(1))
        text = cm.group(2).strip()

    pk_m = re.match(r"^PRIMARY\s+KEY\s*\(", text, re.I)
    if pk_m:
        inner, _ = extract_balanced_parens(text, pk_m.end() - 1)
        cols = normalize_expr(inner)
        name = cname or _next_auto_name(f"{table_name}_pkey", used_constraint_names)
        used_constraint_names.add(name)
        return ConstraintSpec("primary key", name, cols)

    uq_m = re.match(r"^UNIQUE\s*\(", text, re.I)
    if uq_m:
        inner, _ = extract_balanced_parens(text, uq_m.end() - 1)
        cols = normalize_expr(inner)
        col_tokens = re.findall(r"[a-z_][a-z0-9_]*", cols)
        name = cname or _next_auto_name(f"{table_name}_{'_'.join(col_tokens)}_key", used_constraint_names)
        used_constraint_names.add(name)
        return ConstraintSpec("unique", name, cols)

    chk_m = re.match(r"^CHECK\s*\(", text, re.I)
    if chk_m:
        inner, _ = extract_balanced_parens(text, chk_m.end() - 1)
        expr = strip_outer_parens(normalize_expr(inner))
        name = cname or _next_auto_name(f"{table_name}_check", used_constraint_names)
        used_constraint_names.add(name)
        return ConstraintSpec("check", name, expr)

    fk_m = re.match(r"^FOREIGN\s+KEY\s*\(", text, re.I)
    if fk_m:
        inner, end_p = extract_balanced_parens(text, fk_m.end() - 1)
        cols = normalize_expr(inner)
        rest = text[end_p:].lstrip()
        ref_m = re.match(r"^REFERENCES\s+(.*)$", rest, re.I | re.S)
        if ref_m:
            col_tokens = re.findall(r"[a-z_][a-z0-9_]*", cols)
            name = cname or _next_auto_name(f"{table_name}_{'_'.join(col_tokens)}_fkey", used_constraint_names)
            used_constraint_names.add(name)
            return ConstraintSpec("foreign key", name, _parse_fk_expr(cols, ref_m.group(1)))
    return ConstraintSpec("other", cname, normalize_expr(text))


def parse_create_table(stmt, default_schema="public"):
    match = CREATE_TABLE_RE.match(stmt)
    if not match:
        return None
    if_not_exists = bool(match.group(1))
    schema, name = split_qualified(match.group(2))
    if re.match(r"CREATE\s+TEMP", stmt, re.I):
        schema = "pg_temp"
    open_idx = stmt.find("(", match.end())
    if open_idx == -1:
        return TableSpec(schema or default_schema, name, {}, []), if_not_exists
    inner, _ = extract_balanced_parens(stmt, open_idx)
    columns = {}
    constraints = []
    used_names = set()
    for entry in split_top_level_commas(inner):
        if re.match(r"^\s*(?:CONSTRAINT|PRIMARY\s+KEY|UNIQUE|FOREIGN\s+KEY|CHECK|EXCLUDE)\b", entry, re.I):
            constraints.append(parse_table_constraint(entry, name, used_names))
            continue
        col_m = re.match(rf"^\s*({IDENT})\s+(.*)$", entry, re.S)
        if col_m:
            col_name = bare_name(col_m.group(1))
            col_spec, col_cons = parse_column_def(col_name, col_m.group(2), name, used_names)
            columns[col_name] = col_spec
            constraints.extend(col_cons)
    # Mark PRIMARY KEY columns not_null consistently.
    for con in constraints:
        if con.kind == "primary key":
            for pk_col in [c.strip().strip('"').lower() for c in con.expr.split(",")]:
                if pk_col in columns and not columns[pk_col].not_null:
                    c = columns[pk_col]
                    columns[pk_col] = ColumnSpec(c.name, c.data_type, True, c.default_expr, c.generated_expr)
    return TableSpec(schema or default_schema, name, columns, constraints), if_not_exists


def parse_create_index(stmt, default_schema="public"):
    match = CREATE_INDEX_PREFIX_RE.match(stmt)
    if not match:
        return None
    unique = bool(match.group(1))
    if_not_exists = bool(match.group(3))
    idx_name = bare_name(match.group(4)) if match.group(4) else ""
    schema, table = split_qualified(match.group(5))
    method = bare_name(match.group(6)) if match.group(6) else "btree"
    key_raw, pos = extract_balanced_parens(stmt, match.end() - 1)
    key_expr = normalize_expr(key_raw)
    tail = stmt[pos:]
    include_expr = ""
    inc_match = re.search(r"\bINCLUDE\s*\(", tail, re.I)
    if inc_match:
        inc_raw, inc_end = extract_balanced_parens(tail, inc_match.end() - 1)
        include_expr = normalize_expr(inc_raw)
        tail = tail[inc_end:]
    where_expr = ""
    where_match = re.search(r"\bWHERE\s+(.*)$", tail, re.I | re.S)
    if where_match:
        where_expr = normalize_expr(where_match.group(1))
    spec = IndexSpec(
        unique=unique,
        name=idx_name,
        schema=schema or default_schema,
        table=table,
        method=method,
        key_expr=key_expr,
        include_expr=include_expr,
        where_expr=where_expr,
    )
    return spec, if_not_exists


def unquote_literal(literal):
    """The text of a '...' or $tag$...$tag$ literal, or None for other forms."""
    if literal.startswith("'"):
        return literal[1:-1].replace("''", "'")
    if literal.startswith("$"):
        tag_end = literal.index("$", 1) + 1
        return literal[tag_end:-tag_end]
    return None


def _quote_ident(text):
    return text if re.fullmatch(r"[a-z_][a-z0-9_$]*", text) else '"' + text.replace('"', '""') + '"'


def eval_text(expr: str, variables: dict[str, str], schema: str) -> str:
    """Evaluate a PL/pgSQL text expression. Every part that is not a known constant becomes UNKNOWN_TEXT."""
    expr = strip_outer_parens(expr)
    # How 0515 picks the schema. Test databases use another one, production always uses this branch.
    by_schema = re.fullmatch(
        r"case current_schema\(\) when 'public' then ('[^']*') else [^']*'[^']*' end", normalize_expr(expr)
    )
    if by_schema:
        text = unquote_literal(by_schema.group(1))
        return text if schema == "public" and text is not None else UNKNOWN_TEXT
    parts = _split_at(expr, mask_nested(expr), r"\|\|")
    if len(parts) > 1:
        return "".join(eval_text(part, variables, schema) for part in parts)
    if LITERAL_RE.fullmatch(expr):
        text = unquote_literal(expr)
        return UNKNOWN_TEXT if text is None else text
    if re.fullmatch(r"\w+", expr):
        return variables.get(expr.lower(), UNKNOWN_TEXT)
    call = re.match(r"(?:pg_catalog\s*\.\s*)?(format|replace|quote_ident)\s*\(", expr, re.I)
    if not call:
        return UNKNOWN_TEXT
    inner, end = extract_balanced_parens(expr, call.end() - 1)
    args = [eval_text(arg, variables, schema) for arg in split_top_level_commas(inner)]
    name = call.group(1).lower()
    if end != len(expr) or not args or UNKNOWN_TEXT in args[0]:
        return UNKNOWN_TEXT
    if name == "quote_ident" and len(args) == 1:
        return _quote_ident(args[0])
    if name == "replace" and len(args) == 3 and UNKNOWN_TEXT not in args[1] + args[2]:
        return args[0].replace(args[1], args[2])
    if name == "format":
        values = iter(args[1:])

        def fill(spec):
            if spec.group() == "%%":
                return "%"
            value = next(values, UNKNOWN_TEXT)
            if spec.group() not in ("%s", "%I", "%L") or UNKNOWN_TEXT in value:
                return UNKNOWN_TEXT
            quoted = {"%I": _quote_ident(value), "%L": "'" + value.replace("'", "''") + "'"}
            return quoted.get(spec.group(), value)

        return re.sub(r"%.", fill, args[0], flags=re.S)
    return UNKNOWN_TEXT


class PlpgsqlNode:
    """One statement, or one BEGIN/IF/CASE/LOOP with a list of [condition, nodes] branches."""

    def __init__(self, kind, text="", condition=""):
        self.kind = kind
        self.text = text
        self.branches = [[condition, []]]


def parse_plpgsql(body):
    """Split a PL/pgSQL body into (declarations, top-level nodes). Raises ValueError when it cannot."""
    declarations = []
    root = PlpgsqlNode("root")
    stack = [root]
    declaring = False

    def upto(text, keyword):
        found = _first_top_level(text, keyword)
        if not found:
            raise ValueError(f"no {keyword} after `{shorten(text)}`")
        return text[: found.start()].strip(), text[found.end() :].lstrip()

    def push(node):
        stack[-1].branches[-1][1].append(node)
        if node.kind != "statement":
            stack.append(node)

    for rest in split_top_level_statements(body):
        while rest:
            rest = re.sub(r"^(?:<<\s*\w+\s*>>\s*)+", "", rest)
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
                stack[-1].branches.append([condition, []])
            elif word == "CASE":
                push(PlpgsqlNode("case"))
                rest = "WHEN " + upto(rest, "WHEN")[1]
            elif word == "ELSE":
                stack[-1].branches.append(["true", []])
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


def do_block_body(stmt):
    """The body of a DO statement and its offset. Raises ValueError unless it is a plain PL/pgSQL block."""
    literal = LITERAL_RE.search(stmt)
    around = (stmt[: literal.start()] + " " + stmt[literal.end() :]).lower().split() if literal else []
    body = unquote_literal(literal.group()) if literal else None
    if literal is None or body is None or around not in (["do"], ["do", "language", "plpgsql"]):
        raise ValueError("it is not a plain PL/pgSQL block")
    return body, literal.start()


class PlpgsqlRun:
    """Run one DO body against a SchemaState, following only control flow it can decide."""

    def __init__(self, state, body):
        self.state = state
        declarations, self.nodes = parse_plpgsql(body)
        self.may_have_left = False
        self.assigned = set()
        self._collect_assigned(self.nodes)
        self.variables = {}
        for declaration in declarations:
            name = re.match(r"\w+", declaration)
            default = re.search(r":=|=|\bDEFAULT\b", mask_nested(declaration), re.I)
            if not name:
                continue
            name = name.group().lower()
            constant = name not in self.assigned and name not in self.variables
            self.variables[name] = (
                eval_text(declaration[default.end() :], self.variables, state.schema) if default and constant else UNKNOWN_TEXT
            )

    def _collect_assigned(self, nodes):
        """Collect every variable the body can assign, so that only true constants are trusted."""
        for node in nodes:
            text = mask_literals(node.text)
            for names in re.findall(
                r"^(\w+)\s*(?:\[[^\]]*\]\s*)?:?=|\bINTO\s+([\w\s,.]+)|^(?:GET|FETCH)\b(.*)", text, re.I | re.S
            ):
                self.assigned.update(word.lower() for word in re.findall(r"\w+", " ".join(names)))
            if node.kind == "loop" and self._literal_rows(node.text, {}) is None:
                self.assigned.update(self._loop_targets(node.text))
            for _, children in node.branches:
                self._collect_assigned(children)

    @staticmethod
    def _loop_targets(header):
        targets = re.match(r"FOR(?:EACH)?\s+([\w\s,]+?)\s+(?:SLICE\s+\d+\s+)?IN\b", header, re.I)
        return re.findall(r"\w+", targets.group(1).lower()) if targets else []

    def run(self):
        self._run_nodes(self.nodes)

    def _run_nodes(self, nodes):
        for node in nodes:
            if self.may_have_left:
                self.state.maybe("an earlier RETURN, EXIT or CONTINUE can skip it", lambda n=node: self._run_node(n))
            else:
                self._run_node(node)

    def _run_node(self, node):
        if node.kind == "statement":
            self._run_statement(node.text)
        elif node.kind == "block":
            self._run_nodes(node.branches[0][1])
        elif node.kind == "loop":
            self._run_loop(node)
        elif node.kind == "if":
            condition, children = node.branches[0]
            if self._holds(condition):
                self._run_nodes(children)
                return
            for _, children in node.branches:
                self.state.maybe(
                    f"it depends on `IF {shorten(condition)}`, which the linter cannot prove",
                    lambda c=children: self._run_nodes(c),
                )
        else:
            reason = "its CASE branch may not run" if node.kind == "case" else "an EXCEPTION handler can undo it"
            for _, children in node.branches:
                self.state.maybe(reason, lambda c=children: self._run_nodes(c))

    def _run_loop(self, node):
        rows = self._literal_rows(node.text, self.variables)
        if rows is None:
            self.state.maybe(
                f"its loop `{shorten(node.text or 'LOOP')}` may not run", lambda: self._run_nodes(node.branches[0][1])
            )
            return
        outer = self.variables
        for row in rows:
            self.variables = {**outer, **row}
            self._run_nodes(node.branches[0][1])
        self.variables = outer

    def _literal_rows(self, header, variables):
        """Rows of `FOR a, b IN VALUES (...), (...)` as variable bindings, or None for any other loop."""
        values = re.match(r"FOR\s+[\w\s,]+?\s+IN\s+VALUES\b(.*)$", header, re.I | re.S)
        if not values:
            return None
        targets = self._loop_targets(header)
        rows = []
        for raw_row in split_top_level_commas(values.group(1)):
            if not raw_row.startswith("("):
                return None
            inner, end = extract_balanced_parens(raw_row, 0)
            cells = split_top_level_commas(inner)
            if end != len(raw_row) or len(cells) != len(targets):
                return None
            rows.append({
                target: UNKNOWN_TEXT if target in self.assigned else eval_text(cell, variables, self.state.schema)
                for target, cell in zip(targets, cells)
            })
        return rows

    def _holds(self, condition):
        """True when an existence guard is proven to hold for the tracked definitions, otherwise None."""
        text = normalize_expr(condition)

        def value(operand):
            result = eval_text(operand, self.variables, self.state.schema)
            return None if UNKNOWN_TEXT in result else result

        relation = GUARD_RELATION_RE.fullmatch(text)
        if relation:
            schema, name = value(relation.group("schema")), value(relation.group("name"))
            return self.state.relation_exists(schema, name) if schema and name else None
        namespace = GUARD_SCHEMA_RE.fullmatch(text)
        if namespace:
            schema = value(namespace.group("catalog") or namespace.group("function"))
            return self.state.schema_exists(schema) if schema else None
        regclass = re.fullmatch(r"(?:pg_catalog\.)?to_regclass\((.+)\) is not null", text, re.S)
        name = value(regclass.group(1)) if regclass else None
        if name:
            schema, table = split_qualified(name)
            return self.state.relation_exists(schema or self.state.schema, table)
        return None

    def _run_statement(self, text):
        if re.match(r"(?:RETURN|EXIT|CONTINUE)\b", text, re.I):
            self.may_have_left = True
            return
        if re.match(r"(?:NULL|RAISE|ASSERT|GET|OPEN|CLOSE|FETCH|MOVE)\b|\w+\s*:=", text, re.I):
            return
        if not re.match(r"EXECUTE\b", text, re.I):
            if not self.state.run(text) and not re.match(SQL_VERB, text, re.I):
                if re.search(r"\b(?:CREATE|ALTER|DROP|EXECUTE)\b", mask_literals(text), re.I):
                    raise ValueError(f"unknown statement `{shorten(text)}`")
            return
        sql = self._executed_sql(text)
        if UNKNOWN_TEXT not in sql:
            for stmt in split_top_level_statements(sql):
                self.state.run(stmt)
            return
        reason = f"`{shorten(text)}` builds SQL the linter cannot resolve"
        if re.match(r"\s*(?:GRANT|REVOKE)\b", sql, re.I):
            self.state.distrust(reason, ("acl",), text)
        elif re.match(r"\s*(?:SELECT|INSERT|UPDATE|DELETE|ANALYZE|VACUUM|LOCK|NOTIFY|COMMENT)\b", sql, re.I):
            self.state.distrust(reason, ("contract_version", "comment on"), text)
        else:
            self.state.distrust(reason, text=text)

    def _executed_sql(self, text):
        expression = text[len("EXECUTE") :].strip()
        clause = _first_top_level(expression, "(?:USING|INTO)")
        return eval_text(expression[: clause.start()] if clause else expression, self.variables, self.state.schema)


class DoBlockDdl(PlpgsqlRun):
    """Collect the DDL in every branch of a DO body, for the rules that look at one statement at a time."""

    def __init__(self, body, *, may_commit=False):
        super().__init__(SchemaState(), strip_sql_comments(body))
        self.body = body
        self.may_commit = may_commit
        self.statements = {}
        self.unreadable = []
        self._offsets = {}
        self._locate(self.nodes, 0)
        self.run()

    def _locate(self, nodes, pos):
        code = strip_sql_comments(self.body)
        for node in nodes:
            if node.kind == "statement":
                self._offsets[id(node)] = code.index(node.text, pos)
                pos = self._offsets[id(node)] + len(node.text)
            for _, children in node.branches:
                pos = self._locate(children, pos)
        return pos

    def _holds(self, condition):
        return None

    def _run_node(self, node):
        if node.kind != "statement":
            super()._run_node(node)
            return
        start = self._offsets[id(node)]
        end = start + len(node.text)
        executed = re.match(r"EXECUTE\b", node.text, re.I)
        for stmt in split_top_level_statements(self._executed_sql(node.text)) if executed else [node.text]:
            if re.match(r"DO\b", stmt, re.I):
                stmt, unreadable = expand_do_blocks(stmt)
                self.unreadable.extend((start, reason) for _, reason in unreadable)
            elif executed and not re.match(rf"\(*\s*[a-z]+(?![\w{UNKNOWN_TEXT}])", stmt, re.I):
                self.unreadable.append((start, f"`{shorten(node.text)}` builds SQL it cannot resolve"))
                continue
            elif not re.match(DDL_VERB, stmt, re.I) or (self.may_commit and re.match(r"COMMIT|ROLLBACK", stmt, re.I)):
                continue
            elif not executed:
                stmt = self.body[start:end]
            if stmt != self.body[start:end]:
                # Keep the line count, so that findings point at the right line of the file.
                stmt = " ".join(strip_sql_comments(stmt).split()).replace(UNKNOWN_TEXT, UNRESOLVED_NAME)
            kept = self.statements.setdefault((start, end), [])
            if stmt not in kept:
                kept.append(stmt)

    def text(self):
        """The collected DDL on its own lines. Comments stay, because they can hold `squawk-ignore`."""
        code = strip_sql_comments(self.body)
        out = []
        pos = 0

        def gap(end):
            pairs = zip(self.body[pos:end], code[pos:end])
            return "".join(raw if raw != bare or raw == "\n" else " " for raw, bare in pairs)

        for (start, end), statements in sorted(self.statements.items()):
            out.append(gap(start) + "; ".join(statements) + ";")
            out.append("\n" * (self.body.count("\n", start, end) - "".join(statements).count("\n")))
            pos = end
        return "".join(out) + gap(len(self.body))


def expand_do_blocks(sql):
    """Replace every DO block by the DDL it can run, line for line, because squawk reads the body as one string.

    Returns the new text and a list of (line, reason) for the blocks that cannot be read.
    """
    out = []
    unreadable = []
    pos = 0
    code = strip_sql_comments(sql)
    for segment in re.finditer(r"[^;]+", mask_literals(code)):
        block = re.match(r"\s*(DO\b)", segment.group(), re.I)
        if not block:
            continue
        start = segment.start() + block.start(1)
        end = segment.end()
        stmt = code[start:end]
        try:
            body, body_start = do_block_body(stmt)
            ddl = DoBlockDdl(body, may_commit=is_sqlx_no_transaction(sql))
        except ValueError as exc:
            unreadable.append((sql.count("\n", 0, start) + 1, str(exc)))
            continue
        first_line = sql.count("\n", 0, start + body_start) + 1
        unreadable.extend((first_line + body.count("\n", 0, offset), reason) for offset, reason in ddl.unreadable)
        text = "\n" * stmt.count("\n", 0, body_start) + ddl.text()
        out.append(sql[pos:start] + text + "\n" * (stmt.count("\n") - text.count("\n")))
        pos = end + 1
    return "".join(out) + sql[pos:], unreadable


class Unproven(NamedTuple):
    """A definition whose final value the linter cannot establish.

    `was` keeps the last proven value. `named` is true when the SQL names this definition, and false when
    unresolved SQL could have touched anything.
    """

    reason: str
    was: object
    named: bool


class SchemaState:
    """The definitions a database holds after running SQL, as far as they can be proven.

    `defs` maps (kind, schema, name) to an immutable definition. A statement changes `defs` only when
    PostgreSQL certainly runs it and the linter understands its whole effect. An effect that may or may
    not happen turns the affected definitions into `Unproven`, and a later unconditional replacement
    proves them again. `statements` lists what ran without being modelled.
    """

    def __init__(self, defs=None, *, trust_first_version=False):
        self.defs = dict(defs or {})
        self.statements = []
        self.notes = []
        self.built = {}
        self.clock = 0
        self.search_path = self.session_path = ("public",)
        # A contract file has no earlier version to compare its first precondition with.
        self.trust_first_version = trust_first_version

    @property
    def schema(self):
        return self.search_path[0]

    def run_file(self, sql):
        self.search_path = self.session_path
        for stmt in split_top_level_statements(sql):
            self.run(stmt)

    def maybe(self, reason, action):
        """Run an action that PostgreSQL might skip: whatever it would change becomes unproven."""
        defs, built, path, ran = dict(self.defs), dict(self.built), self.search_path, len(self.statements)
        try:
            action()
        finally:
            for key in defs.keys() | self.defs.keys():
                if self.defs.get(key) != defs.get(key):
                    changed = self.defs.get(key)
                    # Only unresolved SQL that leaves the last proven value alone does not name the definition.
                    named = not isinstance(changed, Unproven) or changed.named or changed.was != defs.get(key)
                    self.defs[key] = Unproven(reason, defs.get(key), named)
            self.built = built
            if self.search_path != path:
                self.search_path = UNKNOWN_PATH
            del self.statements[ran:]

    def distrust(self, reason, kinds=None, text=""):
        """Unprove every definition that SQL the linter cannot follow may change. `text` is that SQL."""
        for key, value in self.defs.items():
            if kinds is not None and key[0] not in kinds:
                continue
            # The name of a function key ends in its argument types, and an acl key holds the object as `kind schema.name`.
            schema, _, name = key[1].split(" ")[-1].partition(".") if key[0] == "acl" else (key[1], "", key[2])
            words = [word for word in (schema, name.partition("(")[0]) if word not in ("", "public")]
            named = any(re.search(rf"\b{re.escape(word)}\b", text, re.I) for word in words)
            if isinstance(value, Unproven):
                self.defs[key] = value._replace(named=named or value.named)
            else:
                self.defs[key] = Unproven(reason, value, named)

    def distrust_dependents(self, stmt, names):
        """Unprove the views and functions a CASCADE may drop: those that mention a dropped object, and so on."""
        names = set(names)
        found = True
        while found:
            mention = re.compile(rf"\b(?:{'|'.join(map(re.escape, names))})\b")
            found = [
                key for key, value in self.defs.items()
                if key[0] in (*VIEW_KINDS, *FUNCTION_KINDS) and key[2].partition("(")[0] not in names
                and mention.search(repr(value))
            ]
            for key in found:
                self.defs[key] = Unproven(f"`{shorten(stmt)}` can drop it", self.defs[key], True)
                names.add(key[2].partition("(")[0])

    def _rename_relation(self, key, new_name):
        """Move a view or table, with its privileges, to a new name."""
        definition = self.defs.pop(key)
        moved = definition if isinstance(definition, Unproven) else definition._replace(name=new_name)
        self.define((key[0], key[1], new_name), moved)
        old_target, new_target = f"table {key[1]}.{key[2]}", f"table {key[1]}.{new_name}"
        for acl in [k for k in self.defs if k[0] == "acl" and k[1] == old_target]:
            self.defs[("acl", new_target, *acl[2:])] = self.defs.pop(acl)

    def define(self, key, value):
        self.defs[key] = value
        self.clock += 1
        self.built[key] = self.clock

    def relation_exists(self, schema, name):
        """True when a relation is proven to exist, otherwise None: it may exist outside the tracked SQL."""
        found = [self.defs[key] for key in ((kind, schema, name) for kind in RELATION_KINDS) if key in self.defs]
        return True if found and not any(isinstance(value, Unproven) for value in found) else None

    def schema_exists(self, schema):
        proven = any(
            key[1] == schema and key[0] in RELATION_KINDS and not isinstance(value, Unproven)
            for key, value in self.defs.items()
        )
        return True if proven or schema == "public" else None

    def run(self, stmt):
        for handler in (
            self._run_session,
            self._run_do,
            self._run_contract_version,
            self._run_index,
            self._run_view,
            self._run_function,
            self._run_table,
            self._run_drop,
            self._run_acl,
            self._run_other_object,
        ):
            if handler(stmt):
                return True
        self.statements.append(normalize_expr(stmt))
        return False

    def _run_session(self, stmt):
        path = SEARCH_PATH_RE.match(stmt)
        if path:
            schemas = tuple(split_qualified(p)[1] for p in split_top_level_commas(path.group(2)))
            self.search_path = schemas if all(schemas) else UNKNOWN_PATH
            if (path.group(1) or "").strip().upper() != "LOCAL":
                self.session_path = self.search_path
            return True
        if re.match(
            r"(?:SELECT|PERFORM)\b.*\bset_config\s*\(\s*'search_path'|RESET\s+(?:search_path|ALL)\b|DISCARD\b"
            r"|SET\s+(?:SESSION\s+|LOCAL\s+)?SCHEMA\b",
            stmt,
            re.I | re.S,
        ):
            self.search_path = UNKNOWN_PATH
            return True
        if re.match(r"(?:ROLLBACK|ABORT|PREPARE\s+TRANSACTION)\b", stmt, re.I):
            self.distrust(f"`{shorten(stmt)}` undoes earlier statements")
            return True
        if re.match(OPAQUE_DDL, stmt, re.I):
            self.distrust(f"`{shorten(stmt)}` can change definitions in ways the linter does not follow", text=stmt)
            return True
        return False

    def _run_do(self, stmt):
        if not re.match(r"DO\b", stmt, re.I):
            return False
        self.statements.append(normalize_expr(stmt))
        try:
            PlpgsqlRun(self, do_block_body(stmt)[0]).run()
        except ValueError as exc:
            self.distrust(f"a DO block could not be followed ({exc})", text=stmt)
        return True

    def _run_contract_version(self, stmt):
        verb = re.match(r"(?:INSERT|UPDATE|DELETE|MERGE|TRUNCATE|COPY|WITH)\b", stmt, re.I)
        if not verb or not re.search(r"\bweb_contract_meta\b", strip_string_literals_for_scan(stmt), re.I):
            return False
        current = self.defs.get(CONTRACT_VERSION)

        def unproven():
            if isinstance(current, Unproven):
                return True
            self.defs[CONTRACT_VERSION] = Unproven(
                f"`{shorten(stmt)}` is not `UPDATE web_contract_meta SET contract_version = '<new>' "
                "WHERE singleton AND contract_version = '<old>'`",
                current,
                True,
            )
            return True

        update = CONTRACT_UPDATE_RE.match(stmt)
        if not update:
            return unproven()
        schema, table = split_qualified(update.group(1))
        if table != "web_contract_meta":
            return unproven()
        if self.schema in UNKNOWN_PATH and not schema:
            return unproven()
        if (schema or self.schema) != "public":
            return False
        where = _first_top_level(update.group(2), "WHERE")
        assignments = update.group(2)[: where.start()] if where else update.group(2)
        if _first_top_level(update.group(2), "(?:FROM|RETURNING)"):
            return unproven()
        new = None
        for part in split_top_level_commas(assignments):
            if re.search(r"\bcontract_version\b", mask_literals(part.partition("=")[0].replace('"', "")), re.I):
                literal = re.fullmatch(r'"?contract_version"?\s*=\s*\'([^\']*)\'', part, re.I)
                if not literal:
                    return unproven()
                new = literal.group(1)
        if new is None:
            return True
        predicate = update.group(2)[where.end() :] if where else ""
        for term in _split_at(predicate, mask_nested(predicate), r"\bAND\b"):
            required = re.fullmatch(r'"?contract_version"?\s*=\s*\'([^\']*)\'', strip_outer_parens(term), re.I)
            if required and current is None and self.trust_first_version:
                continue
            if required and isinstance(current, str):
                if required.group(1) != current:
                    self.notes.append(
                        f"the contract_version update to '{new}' only applies to version '{required.group(1)}', "
                        f"and the version before it is '{current}'"
                    )
                    return True
            elif not re.fullmatch(r'"?singleton"?(?:\s*=\s*true|\s+is\s+true)?', strip_outer_parens(term), re.I):
                return unproven()
        self.define(CONTRACT_VERSION, new)
        return True

    def _run_index(self, stmt):
        created = parse_create_index(stmt, self.schema)
        if created is not None:
            spec, if_not_exists = created
            key = ("index", spec.schema, spec.effective_name())
            if key not in self.defs:
                self.define(key, spec)
            elif if_not_exists:
                self.notes.append(
                    f"CREATE INDEX IF NOT EXISTS {key[2]} is a no-op because that index already exists"
                )
            return True
        renamed = ALTER_INDEX_RENAME_RE.match(stmt)
        if renamed:
            schema, name = split_qualified(renamed.group(1))
            old = self.defs.pop(("index", schema or self.schema, name), None)
            if old is not None:
                new_name = bare_name(renamed.group(2))
                self.define(
                    ("index", schema or self.schema, new_name),
                    old if isinstance(old, Unproven) else old._replace(name=new_name),
                )
                return True
        return False

    def _run_view(self, stmt):
        path = tuple(p for p in self.search_path if p not in ("pg_catalog", "pg_temp"))
        created = parse_create_view(stmt, self.schema, path)
        if created is not None:
            spec, or_replace, if_not_exists = created
            key = (spec.kind, spec.schema, spec.name)
            # A plain CREATE raises an error when the view exists, so once it ran the view is this one.
            if key in self.defs and not or_replace and (if_not_exists or not isinstance(self.defs[key], Unproven)):
                outcome = "is a no-op" if if_not_exists else "fails"
                self.notes.append(
                    f"CREATE {spec.kind.upper()} {spec.schema}.{spec.name} {outcome} because it already exists"
                )
                return True
            self.define(key, spec)
            return True

        altered = ALTER_RELATION_RE.match(stmt)
        if not altered:
            return False
        schema, name = split_qualified(altered.group(2))
        keys = [(kind, schema or self.schema, name) for kind in VIEW_KINDS]
        key = next((k for k in keys if k in self.defs), None)
        if key is None:
            return False
        action = altered.group(3)
        renamed = re.fullmatch(rf"RENAME\s+TO\s+({IDENT})", action, re.I)
        options = re.match(r"(SET|RESET)\s*\(", action, re.I)
        view = self.defs[key]
        if re.match(r"OWNER\s+TO\b", action, re.I):
            return False
        if renamed:
            self._rename_relation(key, bare_name(renamed.group(1)))
            return True
        if isinstance(view, Unproven):
            self.defs[key] = view._replace(named=True)
            return True
        current = dict(view.options)
        if options:
            inner, _ = extract_balanced_parens(action, options.end() - 1)
            for option, value in _parse_view_options_str(inner):
                current.pop(option, None)
                if options.group(1).upper() == "SET":
                    current[option] = value
        else:
            # Any other ALTER makes the view differ from its CREATE statement until the next replacement.
            current[normalize_expr(action)] = "altered"
        self.defs[key] = view._replace(options=tuple(sorted(current.items())))
        return True

    def _run_function(self, stmt):
        created = parse_create_function(stmt, self.schema)
        if created is not None:
            key, spec, or_replace = created
            if key in self.defs and not or_replace and not isinstance(self.defs[key], Unproven):
                self.notes.append(f"CREATE {key[0].upper()} {key[1]}.{key[2]} fails because it already exists")
            else:
                self.define(key, spec)
            return True
        altered = re.match(rf"ALTER\s+(FUNCTION|PROCEDURE)\s+({QUALIFIED})", stmt, re.I)
        if not altered or re.search(r"\bOWNER\s+TO\s+\S+$", stmt, re.I):
            return False
        schema, name = split_qualified(altered.group(2))
        tracked = self._functions(altered.group(1).lower(), schema or self.schema, name)
        for key in tracked:
            spec = self.defs[key]
            if not isinstance(spec, Unproven):
                action = normalize_expr(stmt[altered.end() :])
                self.defs[key] = spec._replace(attrs_norm=(*spec.attrs_norm, f"altered:{action}"))
        return bool(tracked)

    def _functions(self, kind, schema, name):
        return [key for key in self.defs if key[:2] == (kind, schema) and key[2].startswith(name + "(")]

    def _run_table(self, stmt):
        created = parse_create_table(stmt, self.schema)
        if created is not None:
            spec, if_not_exists = created
            key = ("table", spec.schema, spec.name)
            if key not in self.defs:
                self.define(key, spec)
            elif if_not_exists:
                self.notes.append(
                    f"CREATE TABLE IF NOT EXISTS {spec.schema}.{spec.name} is a no-op because that table already exists"
                )
            return True
        altered = ALTER_TABLE_STMT_RE.match(stmt)
        if not altered:
            return False
        schema, name = split_qualified(altered.group(1))
        key = ("table", schema or self.schema, name)
        table = self.defs.get(key)
        clauses = split_top_level_commas(altered.group(2))
        if any(re.match(r"DROP\b.*\bCASCADE$", clause, re.I | re.S) for clause in clauses):
            self.distrust_dependents(stmt, [name])
        if not isinstance(table, TableSpec):
            return False
        renamed = re.fullmatch(rf"RENAME\s+TO\s+({IDENT})", altered.group(2), re.I)
        if renamed:
            new_name = bare_name(renamed.group(1))
            self._rename_relation(key, new_name)
            for index_key, index in list(self.defs.items()):
                if isinstance(index, IndexSpec) and (index.schema, index.table) == key[1:]:
                    self.defs[index_key] = index._replace(name=index_key[2], table=new_name)
        else:
            self.defs[key] = alter_table(table, clauses, self.notes)
        return True

    def _run_drop(self, stmt):
        dropped = DROP_OBJECT_RE.match(stmt)
        if not dropped:
            return False
        kind = " ".join(dropped.group(1).lower().split())
        names = dropped.group(2)
        cascade = re.search(r"\bCASCADE$", names, re.I)
        dropped_names = []
        gone = []
        for item in split_top_level_commas(names):
            named = re.match(rf"({QUALIFIED})\s*(\()?", item)
            if not named:
                continue
            schema, name = split_qualified(named.group(1))
            schema = schema or self.schema
            dropped_names.append(name)
            if kind == "schema":
                gone.extend(k for k in self.defs if k[1] == name or (k[0] == "acl" and f" {name}." in k[1]))
            elif kind in FUNCTION_KINDS and named.group(2):
                args, _ = extract_balanced_parens(item, named.end() - 1)
                gone.append((kind, schema, f"{name}({_function_arg_types(args)})"))
            elif kind in FUNCTION_KINDS:
                gone.extend(self._functions(kind, schema, name))
            else:
                gone.append((kind, schema, name))
            if kind in ("view", "materialized view"):
                gone.append(("comment on", "", f"{kind} {schema}.{name}"))
            if kind == "table":
                gone.extend(
                    k for k, v in self.defs.items()
                    if isinstance(v, IndexSpec) and (v.schema, v.table) == (schema, name)
                )
        # Privileges go with the object.
        targets = {f"{'table' if kind in RELATION_KINDS else kind} {key[1]}.{key[2]}" for key in gone if key[0] == kind}
        gone.extend(k for k in self.defs if k[0] == "acl" and k[1] in targets)
        tracked = [key for key in gone if self.defs.pop(key, None) is not None]
        if cascade and dropped_names:
            self.distrust_dependents(stmt, dropped_names)
        return bool(tracked)

    def _run_acl(self, stmt):
        """Track GRANT and REVOKE as one entry per object, grantee and privilege."""
        if not re.match(r"(?:GRANT|REVOKE)\b", stmt, re.I):
            return False
        acl = ACL_RE.fullmatch(stmt)
        tail = " ".join((acl.group(7) or "").lower().split()) if acl else None
        if acl is None or tail not in ("", "with grant option", "cascade", "restrict"):
            self.distrust(f"`{shorten(stmt)}` is not a form the linter follows", ("acl",), stmt)
            return False
        verb, option_for, privileges, kind, objects, grantees, _ = acl.groups()
        kind = " ".join((kind or "table").lower().split())
        for raw_object in split_top_level_commas(objects):
            named = re.match(QUALIFIED, raw_object)
            if not named:
                return False
            schema, name = split_qualified(named.group())
            if kind in ("table", "sequence", *FUNCTION_KINDS, "routine", "type", "domain"):
                name = f"{schema or self.schema}.{name}"
            signature = raw_object[named.end() :].strip()
            target = f"{kind} {name}" + (f"({_function_arg_types(signature[1:-1])})" if signature else "")
            for raw_grantee in split_top_level_commas(grantees):
                grantee = normalize_expr(re.sub(r"^GROUP\s+", "", raw_grantee, flags=re.I))
                for privilege in _expand_privileges(privileges, kind):
                    for key in self._acl_entries(target, grantee, privilege, verb.upper()):
                        held = self.defs.get(key)
                        if option_for:
                            value = "grant" if held == "grant with option" else held
                        elif verb.upper() == "REVOKE":
                            value = "revoke"
                        else:
                            optional = tail == "with grant option" or held == "grant with option"
                            value = "grant with option" if optional else "grant"
                        if value is not None:
                            self.defs[key] = value
        return True

    def _acl_entries(self, target, grantee, privilege, verb):
        """The entry a statement names, plus the tracked entries it covers."""
        entries = [("acl", target, grantee, privilege)]
        in_schema = re.fullmatch(r"all (table|sequence|function|procedure|routine)s in schema (.+)", target)
        for key in self.defs:
            if key[0] != "acl" or key[2] != grantee:
                continue
            covered = in_schema and key[1].startswith(f"{in_schema.group(1)} {in_schema.group(2)}.")
            # Revoking a table privilege also revokes it on every column.
            on_column = verb == "REVOKE" and key[3].startswith(f"{privilege} (")
            if (covered and key[3] == privilege) or (on_column and (covered or key[1] == target)):
                entries.append(key)
        return entries

    def _run_other_object(self, stmt):
        comment = re.fullmatch(r"COMMENT\s+ON\s+(.*?)\s+IS\s+(\S.*)", stmt, re.I | re.S)
        if comment:
            target = normalize_expr(comment.group(1))
            view = re.fullmatch(rf"((?:materialized )?view) ({QUALIFIED})", target)
            if view:
                schema, name = split_qualified(view.group(2))
                target = f"{view.group(1)} {schema or self.schema}.{name}"
            key = ("comment on", "", target)
            value = normalize_expr(comment.group(2))
            if value == "null":
                self.defs.pop(key, None)
            else:
                self.defs[key] = value
            return True
        created = CREATE_OTHER_RE.match(stmt)
        altered = ALTER_OTHER_RE.match(stmt)
        match = created or altered
        if match is None:
            return False
        kind = match.group(1).lower()
        schema, name = split_qualified(match.group(2))
        key = (kind, schema or self.schema, name)
        earlier = self.defs.get(key, ()) if altered else ()
        if not isinstance(earlier, Unproven):
            self.define(key, (*earlier, normalize_expr(stmt)))
        return True


def shorten(stmt, limit=90):
    text = " ".join(stmt.split())
    return text if len(text) <= limit else text[: limit - 3] + "..."


def _expand_privileges(raw, kind):
    expanded = []
    for item in split_top_level_commas(raw):
        privilege = normalize_expr(item)
        if re.fullmatch(r"all(?: privileges)?", privilege):
            singular = re.sub(r"^all (\w+)s in schema$", r"\1", kind)
            expanded.extend(ALL_PRIVILEGES.get(singular, ("all",)))
        else:
            expanded.append("temporary" if privilege == "temp" else privilege)
    return expanded


def alter_table(table, clauses, notes):
    """Return the TableSpec after one ALTER TABLE."""
    columns = dict(table.columns)
    constraints = list(table.constraints)
    used_names = {c.name for c in constraints}
    for clause in clauses:
        add_col = ADD_COLUMN_CLAUSE_RE.match(clause)
        if add_col:
            col_name = bare_name(add_col.group(2))
            if col_name in columns:
                if add_col.group(1):
                    notes.append(
                        f"ADD COLUMN IF NOT EXISTS {table.name}.{col_name} is a no-op because that column already exists"
                    )
                continue
            columns[col_name], col_constraints = parse_column_def(col_name, add_col.group(3), table.name, used_names)
            constraints.extend(col_constraints)
            continue

        drop_col = DROP_COLUMN_CLAUSE_RE.match(clause)
        if drop_col:
            col_name = bare_name(drop_col.group(1))
            columns.pop(col_name, None)
            constraints = [c for c in constraints if not re.search(rf"\b{re.escape(col_name)}\b", c.expr)]
            continue

        ren_col = RENAME_COLUMN_CLAUSE_RE.match(clause)
        if ren_col:
            old_name, new_name = bare_name(ren_col.group(1)), bare_name(ren_col.group(2))
            if old_name in columns:
                columns[new_name] = columns.pop(old_name)._replace(name=new_name)
            continue

        alt_col = ALTER_COLUMN_CLAUSE_RE.match(clause)
        if alt_col and bare_name(alt_col.group(1)) in columns:
            col_name = bare_name(alt_col.group(1))
            action = alt_col.group(2).strip()
            cur = columns[col_name]
            type_m = re.match(r"^(?:SET\s+DATA\s+)?TYPE\s+(.*?)(?:\s+USING\b.*)?$", action, re.I | re.S)
            set_def_m = re.match(r"^SET\s+DEFAULT\s+(.*)$", action, re.I | re.S)
            if type_m:
                cur = cur._replace(data_type=normalize_pg_type(type_m.group(1)))
            elif set_def_m:
                cur = cur._replace(default_expr=normalize_expr(set_def_m.group(1)))
            elif re.match(r"^DROP\s+DEFAULT\b", action, re.I):
                cur = cur._replace(default_expr="")
            elif re.match(r"^SET\s+NOT\s+NULL\b", action, re.I):
                cur = cur._replace(not_null=True)
            elif re.match(r"^DROP\s+NOT\s+NULL\b", action, re.I):
                cur = cur._replace(not_null=False)
            columns[col_name] = cur
            continue

        if ADD_CONSTRAINT_CLAUSE_RE.match(clause):
            constraints.append(parse_table_constraint(re.sub(r"^ADD\s+", "", clause, flags=re.I), table.name, used_names))
            continue

        drop_con = DROP_CONSTRAINT_CLAUSE_RE.match(clause)
        if drop_con:
            constraints = [c for c in constraints if c.name != bare_name(drop_con.group(1))]
            continue

        if not VALIDATE_CONSTRAINT_CLAUSE_RE.match(clause):
            constraints.append(ConstraintSpec("other", "", normalize_expr(clause)))
    return table._replace(columns=columns, constraints=constraints)


def is_watched_non_migration_sql(rel_path):
    if rel_path in WATCHED_CONTRACT_SQL:
        return True
    if rel_path in EXEMPT_SQL_FILES:
        return False
    parts = PurePosixPath(rel_path).parts
    if not rel_path.endswith(".sql"):
        return False
    if parts[0] == "sql":
        return True
    if len(parts) >= 4 and parts[0] == "crates" and parts[2] == "sql":
        return True
    return False


def _git(git_root, *args):
    try:
        return subprocess.run(
            ["git", "-C", str(git_root), *args],
            check=False,
            capture_output=True,
            timeout=GIT_TIMEOUT_SECONDS,
        )
    except subprocess.TimeoutExpired as exc:
        raise LintError(f"git {' '.join(args)} timed out after {GIT_TIMEOUT_SECONDS}s") from exc
    except OSError as exc:
        raise LintError(f"failed to run git: {exc}") from exc


def resolve_git_context(root, base_ref):
    """Return (git_root, base_commit) or (None, None) when root is not in a Git repo."""
    if base_ref:
        rev = _git(root, "rev-parse", "--verify", "--end-of-options", f"{base_ref}^{{commit}}")
        if rev.returncode != 0:
            raise LintError(f"cannot resolve baseline ref {base_ref!r}")
        return root, rev.stdout.decode("utf-8", "replace").strip()

    probe = _git(root, "rev-parse", "--show-toplevel")
    if probe.returncode != 0:
        return None, None
    git_root = Path(probe.stdout.decode("utf-8", "replace").strip())
    head = _git(git_root, "rev-parse", "--verify", "--quiet", "HEAD^{commit}")
    if head.returncode != 0:
        return git_root, None
    return git_root, head.stdout.decode("utf-8", "replace").strip()


def resolve_effect_base(git_root, head_commit, explicit_base_ref):
    """Resolve branch base for contract/schema SQL final-effect verification.

    In CI (--base-ref set), uses that exact base commit. At commit time (no --base-ref),
    aligns migration-first split commits and `git commit --amend` on feature branches or
    unpushed local commits ahead of origin/main, while staying strict against HEAD on a
    standalone default branch with no remote.
    """
    if explicit_base_ref or not head_commit:
        return head_commit

    branch_res = _git(git_root, "symbolic-ref", "--short", "-q", "HEAD")
    branch = branch_res.stdout.decode("utf-8", "replace").strip() if branch_res.returncode == 0 else ""

    if branch in ("main", "master"):
        candidates = (f"origin/{branch}",)
    else:
        candidates = ("origin/main", "main", "origin/master", "master")

    best_base = None
    best_dist = None
    for cand in candidates:
        rev = _git(git_root, "rev-parse", "--verify", "--quiet", f"{cand}^{{commit}}")
        if rev.returncode != 0:
            continue
        mb = _git(git_root, "merge-base", head_commit, rev.stdout.decode("utf-8", "replace").strip())
        if mb.returncode != 0:
            continue
        mb_sha = mb.stdout.decode("utf-8", "replace").strip()
        if mb_sha == head_commit:
            continue
        cnt = _git(git_root, "rev-list", "--count", f"{mb_sha}..{head_commit}")
        if cnt.returncode != 0:
            continue
        dist = int(cnt.stdout.decode("utf-8", "replace").strip() or "0")
        if dist > 0 and (best_dist is None or dist < best_dist):
            best_dist = dist
            best_base = mb_sha
    return best_base or head_commit


def base_tree_blobs(git_root, base_commit):
    if not base_commit:
        return {}
    result = _git(git_root, "ls-tree", "-r", "-z", base_commit)
    if result.returncode != 0:
        raise LintError(f"cannot list tree for baseline {base_commit}")
    blobs = {}
    for record in result.stdout.decode("utf-8", "surrogateescape").split("\0"):
        if not record:
            continue
        meta, path = record.split("\t", 1)
        parts = meta.split()
        if len(parts) >= 3 and parts[1] == "blob":
            blobs[path] = parts[2]
    return blobs


def read_base_file(git_root, base_commit, rel_path):
    if not base_commit:
        return ""
    result = _git(git_root, "show", f"{base_commit}:{rel_path}")
    if result.returncode != 0:
        return ""
    return result.stdout.decode("utf-8", "replace")


def _migration_order_key(rel):
    """Production applies the whole cutover chain, then the whole store chain (staging_migrate.rs)."""
    match = MIGRATION_PATH.fullmatch(rel)
    crate = PurePosixPath(rel).parts[1]
    chain = CHAIN_ORDER.index(crate) if crate in CHAIN_ORDER else len(CHAIN_ORDER)
    return (chain, int(match.group(1)) if match else 10**9, rel)


def discover_changed_files(root, git_root, base_commit):
    """Find new/changed migrations and new/changed/deleted watched non-migration SQL files."""
    blobs = base_tree_blobs(git_root, base_commit)
    changed_migrations = []
    changed_sql = set()

    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for mig_dir in sorted(crates_dir.glob("*/migrations")):
            if not mig_dir.is_dir() or mig_dir.is_symlink():
                continue
            for path in sorted(mig_dir.glob("*.sql")):
                if not path.is_file() or path.is_symlink():
                    continue
                rel = path.relative_to(root).as_posix()
                if not MIGRATION_PATH.fullmatch(rel):
                    continue
                if blobs.get(rel) != git_blob_sha1(path.read_bytes()):
                    changed_migrations.append(rel)

    candidate_dirs = [root / "sql"]
    if crates_dir.is_dir():
        candidate_dirs.extend(sorted(crates_dir.glob("*/sql")))
    for directory in candidate_dirs:
        if not directory.is_dir() or directory.is_symlink():
            continue
        for path in sorted(directory.rglob("*.sql")):
            if not path.is_file() or path.is_symlink():
                continue
            rel = path.relative_to(root).as_posix()
            if not is_watched_non_migration_sql(rel):
                continue
            if blobs.get(rel) != git_blob_sha1(path.read_bytes()):
                changed_sql.add(rel)

    for rel in blobs:
        if is_watched_non_migration_sql(rel) and not (root / rel).is_file():
            changed_sql.add(rel)

    return sorted(changed_migrations, key=_migration_order_key), sorted(changed_sql)


def deployed_state(root, pending):
    """Fold every migration outside this change, so that earlier drops and renames count."""
    state = SchemaState()
    paths = [path.relative_to(root).as_posix() for path in (root / "crates").glob("*/migrations/*.sql")]
    for rel in sorted(paths, key=_migration_order_key):
        if MIGRATION_PATH.fullmatch(rel) and rel not in pending:
            state.run_file((root / rel).read_text(encoding="utf-8", errors="replace"))
    return state


def tables_created_before(root, migration_rel):
    """Tables created by migrations numbered strictly earlier than migration_rel."""
    match = MIGRATION_PATH.fullmatch(migration_rel)
    target_num = int(match.group(1)) if match else 10**9
    tables = set()
    crates_dir = root / "crates"
    if not crates_dir.is_dir():
        return tables
    for mig_dir in sorted(crates_dir.glob("*/migrations")):
        if not mig_dir.is_dir() or mig_dir.is_symlink():
            continue
        for path in sorted(mig_dir.glob("*.sql")):
            rel = path.relative_to(root).as_posix()
            m = MIGRATION_PATH.fullmatch(rel)
            if not m or int(m.group(1)) >= target_num:
                continue
            cleaned = strip_sql_comments(path.read_text(encoding="utf-8", errors="replace"))
            for created in CREATE_TABLE_RE.finditer(cleaned):
                tables.add(bare_name(created.group(2)))
    return tables


def check_large_table_indexes(changed_migrations, root):
    problems = []
    for rel in changed_migrations:
        sql = (root / rel).read_text(encoding="utf-8", errors="replace")
        cleaned = strip_sql_comments(sql)
        stmts = split_top_level_statements(cleaned)
        in_block = any(re.match(r"DO\b", stmt, re.I) for stmt in stmts)

        if any(CONCURRENT_DDL_RE.search(stmt) for stmt in stmts if not re.match(r"COMMENT\s+ON\b", stmt, re.I)):
            if not is_sqlx_no_transaction(sql):
                problems.append(
                    f"{rel}: [ban-concurrent-index-creation-in-transaction] CONCURRENTLY cannot run "
                    "inside sqlx's default transaction; start the file at byte 0 with `-- no-transaction` "
                    "(exact lowercase prefix required by sqlx)"
                )
            elif len(stmts) != 1 or in_block:
                problems.append(
                    f"{rel}: [ban-concurrent-index-creation-in-transaction] sqlx sends the whole "
                    "migration in one PostgreSQL simple-protocol Query, so multi-statement `-- no-transaction` "
                    "files run inside an implicit transaction block, and so does a DO block; keep a CONCURRENTLY "
                    "migration to a single SQL statement"
                )

        prior_tables = tables_created_before(root, rel)
        created_fresh_here = set()
        for stmt in split_top_level_statements(expand_do_blocks(sql)[0]):
            for created in CREATE_TABLE_RE.finditer(stmt):
                table = bare_name(created.group(2))
                if table not in prior_tables:
                    created_fresh_here.add(table)
            for idx in CREATE_INDEX_RE.finditer(stmt):
                if idx.group(1):
                    continue
                table = bare_name(idx.group(4))
                if table in LARGE_TABLES and table not in created_fresh_here:
                    problems.append(
                        f"{rel}: [large-table-index-not-concurrent] CREATE INDEX on large table "
                        f"{table!r} without CONCURRENTLY blocks live writes; start a standalone "
                        "single-statement migration with `-- no-transaction` at byte 0 and use `CREATE INDEX CONCURRENTLY`"
                    )
            alter_tbl = ALTER_TABLE_STMT_RE.search(stmt)
            if alter_tbl:
                table = bare_name(alter_tbl.group(1))
                if table in LARGE_TABLES and table not in created_fresh_here:
                    for clause in split_top_level_commas(alter_tbl.group(2)):
                        add_col = ADD_COLUMN_CLAUSE_RE.match(clause)
                        if not add_col:
                            continue
                        col_name = bare_name(add_col.group(2))
                        rest = add_col.group(3)
                        if has_volatile_default_or_rewrite(rest):
                            problems.append(
                                f"{rel}: [large-table-volatile-default] ADD COLUMN {col_name!r} on large "
                                f"table {table!r} with a volatile DEFAULT, SERIAL/IDENTITY, or GENERATED STORED expression "
                                "rewrites the table under ACCESS EXCLUSIVE lock; add nullable, backfill in batches, then set default"
                            )
    return problems


def _diff_table_specs(before_tbl, after_tbl, state_tbl, qual):
    diffs = []
    if state_tbl is None:
        return [f"table {qual} was not created"]

    # Check added, modified, and removed columns by exact ColumnSpec.
    all_cols = sorted(set(before_tbl.columns) | set(after_tbl.columns))
    for col in all_cols:
        b_col = before_tbl.columns.get(col)
        a_col = after_tbl.columns.get(col)
        if b_col == a_col:
            continue
        s_col = state_tbl.columns.get(col)
        if a_col is None:
            if s_col is not None:
                diffs.append(f"table {qual} removed column {col} was not dropped")
        elif s_col != a_col:
            diffs.append(
                f"table {qual} column {col} final definition does not match "
                f"(expected type={a_col.data_type!r} not_null={a_col.not_null} default={a_col.default_expr!r})"
            )

    # Check added and removed constraints by semantic key (kind, expr).
    b_cons = {c.semantic_key() for c in before_tbl.constraints}
    a_cons = {c.semantic_key() for c in after_tbl.constraints}
    s_cons = {c.semantic_key() for c in state_tbl.constraints}
    for ck in sorted(a_cons - b_cons):
        if ck not in s_cons:
            diffs.append(f"table {qual} constraint {ck[0]} ({ck[1]}) is not applied")
    for ck in sorted(b_cons - a_cons):
        if ck in s_cons:
            diffs.append(f"table {qual} old constraint {ck[0]} ({ck[1]}) was not dropped")
    return diffs


def _label(key, value):
    kind = key[0]
    if key == CONTRACT_VERSION:
        return f"contract_version '{value}'" if isinstance(value, str) else "contract_version"
    if kind == "acl":
        return f"{key[3]} privilege on {key[1]} for {key[2]}"
    if kind == "index" and isinstance(value, IndexSpec):
        return value.label()
    return f"{kind} {key[1]}.{key[2]}" if key[1] else f"{kind} {key[2]}"


def _definition_gap(key, before, after, migrated, rel, whole_change):
    """Say how the migrated database differs from the edited file for one definition, or return []."""
    b, a, s = (state.defs.get(key) for state in (before, after, migrated))
    label = _label(key, a if a is not None else b)
    if b == a:
        # The file does not change it. At commit time the matching edit may still follow.
        untouched = isinstance(s, Unproven) and not s.named and s.was == a
        if not whole_change or s == a or key[0] == "table" or untouched:
            return []
        action = "drop" if s is None else "may change" if isinstance(s, Unproven) else "change"
        return [f"{label} is unchanged in {rel}, but the migrations {action} it{_why(s)}"]
    if isinstance(a, Unproven):
        return [f"{label} cannot be verified from {rel}: {a.reason}"]
    if key[0] == "acl" and a is None:
        # Dropping a statement from the file does not undo it: the opposite statement does.
        wanted = "revoke" if str(b).startswith("grant") else "grant"
        done = s is None or (isinstance(s, str) and s.startswith(wanted))
        return [] if done else [f"removed {label} was not undone with {wanted.upper()}{_why(s)}"]
    if a is None:
        return [] if s is None or key == CONTRACT_VERSION else [f"removed {label} was not dropped{_why(s)}"]
    if isinstance(s, Unproven):
        return [f"{label} cannot be verified{_why(s)}"]
    if key[0] == "table":
        return _diff_table_specs(b or TableSpec(key[1], key[2], {}, []), a, s, f"{key[1]}.{key[2]}")
    if key[0] == "index":
        applied = [v for v in migrated.defs.values() if isinstance(v, IndexSpec) and v.signature() == a.signature()]
        return [] if any(not a.name or v.effective_name() == a.name for v in applied) else [label]
    if s == a:
        return []
    if s == b:
        return [f"{label} definition was not updated"]
    return [f"{label} final definition in migrations does not match {rel}"]


def _why(value):
    return f": {value.reason}" if isinstance(value, Unproven) else ""


def _output_columns(view):
    """The select list, which is what a `SELECT *` on top of the view was expanded from."""
    from_kw = None if view.query_norm.startswith("with ") else _first_top_level(view.query_norm, "FROM")
    return view.col_list, view.query_norm[: from_kw.start()] if from_kw else view.query_norm


def _stale_star_views(before, after, migrated):
    """PostgreSQL expands `SELECT *` when a view is created, so a view over a reshaped view must be replaced after it."""
    gaps = []
    views = {k: v for k, v in after.defs.items() if isinstance(v, ViewSpec)}
    reshaped = [
        k for k, v in views.items()
        if isinstance(before.defs.get(k), ViewSpec) and _output_columns(before.defs[k]) != _output_columns(v)
    ]
    for key, view in views.items():
        if not re.search(r"(?:\.|\bselect |\bdistinct )\*", mask_literals(view.query_norm)):
            continue
        sources = [k for k in reshaped if re.search(rf"\b{re.escape(k[1])}\.{re.escape(k[2])}\b", view.query_norm)]
        if not sources or key not in before.defs:
            continue
        if any(migrated.built.get(key, 0) <= migrated.built.get(source, 0) for source in sources):
            named = ", ".join(f"{k[1]}.{k[2]}" for k in sources)
            gaps.append(f"view {key[1]}.{key[2]} selects * from {named} and must be replaced after it")
        reshaped.append(key)
    return gaps


def unapplied_definitions(rel, before_text, after_text, migrations, deployed_defs=None, *, whole_change=True):
    """List what the ordered migration texts do not bring from before_text to after_text.

    `whole_change` is false at commit time, when later commits may still add the other half.
    """
    before = SchemaState(trust_first_version=True)
    before.run_file(before_text)
    after = SchemaState(trust_first_version=True)
    after.run_file(after_text)
    migrated = SchemaState({**(deployed_defs or {}), **before.defs})
    for sql in migrations:
        migrated.run_file(sql)

    gaps = []
    for key in sorted(before.defs.keys() | after.defs.keys()):
        gaps.extend(_definition_gap(key, before, after, migrated, rel, whole_change))
    gaps.extend(_stale_star_views(before, after, migrated))

    # Statements without a model have to run in a migration exactly as the file has them.
    added, removed = Counter(after.statements), Counter(before.statements)
    for stmt in added - removed:
        if stmt not in migrated.statements:
            gaps.append(f"statement `{shorten(stmt)}` is not in a migration")
    for stmt in removed - added:
        if re.match(r"(?:grant|revoke)\b", stmt):
            gaps.append(f"removing `{shorten(stmt)}` undoes nothing; keep it and append the opposite statement")
        elif not migrations:
            gaps.append(f"removed statement `{shorten(stmt)}` has no migration")
    return gaps, migrated.notes


def check_unapplied_sql_files(changed_sql, effect_migrations, root, git_root, base_commit, *, whole_change=True):
    problems = []
    if not changed_sql:
        return problems

    ordered_migs = sorted(effect_migrations, key=_migration_order_key)
    migration_texts = [(root / rel).read_text(encoding="utf-8", errors="replace") for rel in ordered_migs]
    deployed = deployed_state(root, set(ordered_migs))

    for rel in changed_sql:
        target_path = root / rel
        if rel in WATCHED_CONTRACT_SQL and not target_path.is_file():
            problems.append(
                f"{rel}: [unapplied-sql-file] watched contract SQL file was deleted; "
                "keep contract SQL mirrors intact or migrate and retire them explicitly"
            )
            continue
        # A deleted file defines nothing, so the migrations have to retire all of it.
        after_text = target_path.read_text(encoding="utf-8", errors="replace") if target_path.is_file() else ""
        before_text = read_base_file(git_root, base_commit, rel)
        gaps, notes = unapplied_definitions(
            rel, before_text, after_text, migration_texts, deployed.defs, whole_change=whole_change
        )
        if gaps:
            hint = f" ({'; '.join(dict.fromkeys(notes))})" if notes else ""
            problems.append(
                f"{rel}: [unapplied-sql-file] changed SQL definition(s) ({'; '.join(gaps)}) are not produced "
                f"by migrations in this change{hint}; deploys do not run this file on existing databases "
                "(add or update a migration matching the exact final definition)"
            )
    return problems


def _platform_key():
    sys_name = platform.system().lower()
    machine = platform.machine().lower()
    if machine in ("x86_64", "amd64"):
        arch = "x86_64"
    elif machine in ("aarch64", "arm64"):
        arch = "arm64" if sys_name == "darwin" else "aarch64"
    else:
        arch = machine
    return (sys_name, arch)


def _sha256_file(path):
    hasher = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            hasher.update(chunk)
    return hasher.hexdigest()


def resolve_squawk():
    key = _platform_key()
    if key not in SQUAWK_RELEASES:
        raise LintError(f"unsupported platform for squawk {SQUAWK_VERSION}: {key[0]}/{key[1]}")
    asset, expected_sha = SQUAWK_RELEASES[key]

    override = os.environ.get("SQUAWK_BIN", "").strip()
    local = override or shutil.which("squawk")
    if local and Path(local).is_file() and _sha256_file(Path(local)) == expected_sha:
        return str(Path(local).resolve())
    if override:
        raise LintError(f"SQUAWK_BIN must point to the verified squawk {SQUAWK_VERSION} binary")

    cache_base = Path(
        os.environ.get("RUNNER_TEMP")
        or os.environ.get("XDG_CACHE_HOME")
        or (Path.home() / ".cache")
    )
    cached = cache_base / "squawk" / SQUAWK_VERSION / asset
    if cached.is_file() and _sha256_file(cached) == expected_sha:
        return str(cached)

    cached.parent.mkdir(parents=True, exist_ok=True)
    url = f"https://github.com/sbdchd/squawk/releases/download/v{SQUAWK_VERSION}/{asset}"
    fd, tmp_name = tempfile.mkstemp(prefix=f"{asset}.", dir=str(cached.parent))
    os.close(fd)
    tmp_path = Path(tmp_name)
    try:
        dl = subprocess.run(
            [
                "curl",
                "-fsSL",
                "--proto",
                "=https",
                "--tlsv1.2",
                "--connect-timeout",
                "15",
                "--max-time",
                "60",
                "-o",
                str(tmp_path),
                url,
            ],
            check=False,
            capture_output=True,
            text=True,
            timeout=DOWNLOAD_TIMEOUT_SECONDS,
        )
        if dl.returncode != 0:
            raise LintError(f"failed to download squawk {SQUAWK_VERSION}: {dl.stderr.strip()}")
        actual_sha = _sha256_file(tmp_path)
        if actual_sha != expected_sha:
            raise LintError(
                f"squawk {asset} SHA-256 mismatch: expected {expected_sha}, got {actual_sha}"
            )
        os.chmod(tmp_path, 0o755)
        os.replace(tmp_path, cached)
    except subprocess.TimeoutExpired as exc:
        tmp_path.unlink(missing_ok=True)
        raise LintError(f"downloading squawk {SQUAWK_VERSION} timed out") from exc
    except OSError as exc:
        tmp_path.unlink(missing_ok=True)
        raise LintError(f"failed to install squawk {SQUAWK_VERSION}: {exc}") from exc
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise
    return str(cached)


def _run_squawk_batch(squawk_bin: str, config: Path, rel_files: list[str], root: Path, *, assume_in_tx: bool) -> list[str]:
    if not rel_files:
        return []
    cmd = [squawk_bin, "-c", str(config), "--reporter", "json"]
    if not assume_in_tx:
        cmd.append("--no-assume-in-transaction")
    cmd.extend(str(root / rel) for rel in rel_files)
    try:
        result = subprocess.run(
            cmd,
            check=False,
            capture_output=True,
            text=True,
            timeout=SQUAWK_TIMEOUT_SECONDS,
        )
    except subprocess.TimeoutExpired as exc:
        raise LintError(f"squawk timed out after {SQUAWK_TIMEOUT_SECONDS}s") from exc
    except OSError as exc:
        raise LintError(f"failed to execute squawk: {exc}") from exc

    raw = result.stdout.strip()
    if not raw:
        if result.returncode != 0:
            raise LintError(f"squawk failed: {result.stderr.strip()}")
        return []

    try:
        findings = intake.expect_list(intake.parse_json(raw), label="Squawk findings")
    except (ValueError, RecursionError) as exc:
        raise LintError(f"invalid squawk JSON output: {exc}") from exc

    problems = []
    root_prefix = str(root.resolve()) + os.sep
    for index, value in enumerate(findings):
        label = f"Squawk findings[{index}]"
        item = intake.expect_object(value, label=label, error=LintError)
        file_path = intake.require_str(item, "file", label=label, error=LintError)
        if file_path.startswith(root_prefix):
            file_path = file_path[len(root_prefix) :]
        line = intake.require_int(item, "line", label=label, error=LintError) + 1
        rule = intake.optional_str(item, "rule_name", label=label, error=LintError) or "squawk"
        msg = intake.require_str(item, "message", label=label, error=LintError).strip()
        help_text = (intake.optional_str(item, "help", label=label, error=LintError) or "").strip()
        suffix = f" ({help_text})" if help_text else ""
        problems.append(f"{file_path}:{line}: [{rule}] {msg}{suffix}")
    return problems


def run_squawk(changed_migrations, root):
    if not changed_migrations:
        return []
    config = root / ".squawk.toml"
    if not config.is_file():
        config = ROOT / ".squawk.toml"
    if not config.is_file():
        raise LintError("missing .squawk.toml configuration")

    squawk_bin = resolve_squawk()
    problems = []
    tx_files = []
    no_tx_files = []
    with tempfile.TemporaryDirectory(prefix="squawk-") as tmp:
        expanded_root = Path(tmp).resolve()
        for rel in changed_migrations:
            sql = (root / rel).read_text(encoding="utf-8", errors="replace")
            expanded, unreadable = expand_do_blocks(sql)
            problems.extend(
                f"{rel}:{line}: [unreadable-do-block] this DO block cannot be checked: {reason}; "
                "write its SQL so that the check can read it (docs/migrations.md)"
                for line, reason in unreadable
            )
            (expanded_root / rel).parent.mkdir(parents=True, exist_ok=True)
            (expanded_root / rel).write_text(expanded, encoding="utf-8")
            if is_sqlx_no_transaction(sql):
                no_tx_files.append(rel)
            else:
                tx_files.append(rel)
        problems.extend(_run_squawk_batch(squawk_bin, config, tx_files, expanded_root, assume_in_tx=True))
        problems.extend(_run_squawk_batch(squawk_bin, config, no_tx_files, expanded_root, assume_in_tx=False))
    return problems


def lint_changed_files(root, *, base_ref=None):
    """Run squawk + custom SQL migration checks on files changed relative to base_ref/HEAD."""
    git_root, base_commit = resolve_git_context(root, base_ref)
    if git_root is None:
        return []

    changed_migrations, changed_sql = discover_changed_files(root, git_root, base_commit)
    if not changed_migrations and not changed_sql:
        return []

    problems = []
    problems.extend(run_squawk(changed_migrations, root))
    problems.extend(check_large_table_indexes(changed_migrations, root))

    effect_base = resolve_effect_base(git_root, base_commit, base_ref)
    if effect_base and effect_base != base_commit:
        effect_migrations, effect_sql = discover_changed_files(root, git_root, effect_base)
    else:
        effect_migrations, effect_sql = changed_migrations, changed_sql

    problems.extend(
        check_unapplied_sql_files(
            effect_sql, effect_migrations, root, git_root, effect_base, whole_change=bool(base_ref)
        )
    )
    if base_commit and changed_migrations:
        problems.extend(
            rollback_safe.check_files(git_root, base_commit, changed_migrations, root=root)
        )
    return problems


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT, help="workspace root to inspect")
    parser.add_argument("--base-ref", default="", help="Git baseline ref (defaults to HEAD)")
    parser.add_argument("files", nargs="*", help="optional explicit migration files to lint directly")
    args = parser.parse_args(argv)
    root = args.root.resolve()
    try:
        if args.files:
            rels = []
            for raw in args.files:
                p = Path(raw)
                rel = p.resolve().relative_to(root).as_posix() if p.is_absolute() else PurePosixPath(raw).as_posix()
                rels.append(rel)
            problems = run_squawk(rels, root) + check_large_table_indexes(rels, root)
        else:
            problems = lint_changed_files(root, base_ref=args.base_ref or None)
    except (LintError, OSError) as exc:
        print(f"SQL migration lint error: {exc}", file=sys.stderr)
        return 1

    if problems:
        for problem in problems:
            print(f"SQL migration lint failed: {problem}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
