#!/usr/bin/env python3
"""Lint new and changed SQL migrations and contract SQL files.

Runs pinned squawk (.squawk.toml) plus three repo-specific checks:
1. Changed schema/view SQL files that no migration applies (#3581).
2. Non-concurrent CREATE INDEX on existing large tables.
3. Changes that the live release cannot read (via check_migration_rollback_safe).
"""

import argparse
import hashlib
import os
from pathlib import Path, PurePosixPath
import platform
import re
import shutil
import subprocess
import sys
import tempfile

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))
import check_migration_rollback_safe as rollback_safe  # noqa: E402
from script_intake import decode_json  # noqa: E402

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

# Busy or append-only tables where a blocking CREATE INDEX stalls live writes.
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

CREATE_TABLE_RE = re.compile(
    rf"\bCREATE\s+(?:UNLOGGED\s+|TEMP(?:ORARY)?\s+)?TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?({QUALIFIED})(?=\s|\(|$)",
    re.I,
)
CREATE_INDEX_RE = re.compile(
    rf"\bCREATE\s+(?:UNIQUE\s+)?INDEX\s+(CONCURRENTLY\s+)?(?:IF\s+NOT\s+EXISTS\s+)?(?:(?!ON\b)({IDENT})\s+)?ON\s+(?:ONLY\s+)?({QUALIFIED})(?=\s|\(|$)",
    re.I,
)
CONCURRENT_DDL_RE = re.compile(
    r"\b(?:CREATE\s+(?:UNIQUE\s+)?INDEX|DROP\s+INDEX|REINDEX\s+(?:INDEX|TABLE|SCHEMA|DATABASE|SYSTEM))\s+CONCURRENTLY\b",
    re.I,
)
DDL_CREATE_OBJECT_RE = re.compile(
    rf"\bCREATE\s+(?:OR\s+REPLACE\s+)?(?:(?:UNLOGGED|TEMP(?:ORARY)?)\s+)?"
    rf"(MATERIALIZED\s+VIEW|VIEW|TABLE|FUNCTION|PROCEDURE|TRIGGER|TYPE)\s+"
    rf"(?:IF\s+NOT\s+EXISTS\s+)?({QUALIFIED})(?=\s|\(|$|;)",
    re.I,
)
ALTER_DROP_OBJECT_RE = re.compile(
    rf"\b(?:ALTER|DROP)\s+(MATERIALIZED\s+VIEW|VIEW|TABLE|FUNCTION|PROCEDURE|TRIGGER|TYPE|INDEX)\s+"
    rf"(?:CONCURRENTLY\s+)?(?:IF\s+EXISTS\s+)?(?:ONLY\s+)?({QUALIFIED})(?=\s|\(|$|;|,)",
    re.I,
)
MIGRATION_DDL_VERB_RE = re.compile(r"\b(?:CREATE|ALTER|DROP|GRANT|REVOKE|EXECUTE)\b", re.I)


class LintError(RuntimeError):
    pass


def bare_name(identifier):
    return identifier.split(".")[-1].strip().strip('"').lower()


def is_sqlx_no_transaction(sql):
    """Match sqlx-core's exact byte-0 `-- no-transaction` directive."""
    prefix = "-- no-transaction"
    if not sql.startswith(prefix):
        return False
    return len(sql) == len(prefix) or sql[len(prefix)] in (" ", "\t", "\r", "\n")


def git_blob_sha1(data):
    header = f"blob {len(data)}\0".encode("ascii")
    return hashlib.sha1(header + data).hexdigest()


def strip_sql_comments(sql):
    """Strip -- and /* ... */ comments while preserving string and dollar-quoted literals."""
    out = []
    i = 0
    n = len(sql)
    while i < n:
        ch = sql[i]
        if ch == "-" and i + 1 < n and sql[i + 1] == "-":
            newline = sql.find("\n", i + 2)
            if newline == -1:
                break
            out.append("\n")
            i = newline + 1
        elif ch == "/" and i + 1 < n and sql[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if sql[i] == "/" and i + 1 < n and sql[i + 1] == "*":
                    depth += 1
                    i += 2
                elif sql[i] == "*" and i + 1 < n and sql[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    if sql[i] == "\n":
                        out.append("\n")
                    i += 1
            out.append(" ")
        elif ch in ("'", '"'):
            quote = ch
            out.append(ch)
            i += 1
            while i < n:
                out.append(sql[i])
                if sql[i] == quote:
                    if i + 1 < n and sql[i + 1] == quote:
                        out.append(sql[i + 1])
                        i += 2
                        continue
                    i += 1
                    break
                i += 1
        elif ch == "$":
            tag_match = re.match(r"\$(?:[A-Za-z_][A-Za-z0-9_]*)?\$", sql[i:])
            if tag_match:
                tag = tag_match.group(0)
                end = sql.find(tag, i + len(tag))
                if end == -1:
                    out.append(sql[i:])
                    break
                out.append(sql[i : end + len(tag)])
                i = end + len(tag)
            else:
                out.append(ch)
                i += 1
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def split_top_level_statements(sql):
    """Split comment-stripped SQL on semicolons outside quotes and dollar-quoted strings."""
    cleaned = strip_sql_comments(sql)
    statements = []
    buf = []
    i = 0
    n = len(cleaned)
    while i < n:
        ch = cleaned[i]
        if ch in ("'", '"'):
            quote = ch
            buf.append(ch)
            i += 1
            while i < n:
                buf.append(cleaned[i])
                if cleaned[i] == quote:
                    if i + 1 < n and cleaned[i + 1] == quote:
                        buf.append(cleaned[i + 1])
                        i += 2
                        continue
                    i += 1
                    break
                i += 1
        elif ch == "$":
            tag_match = re.match(r"\$(?:[A-Za-z_][A-Za-z0-9_]*)?\$", cleaned[i:])
            if tag_match:
                tag = tag_match.group(0)
                end = cleaned.find(tag, i + len(tag))
                if end == -1:
                    buf.append(cleaned[i:])
                    break
                buf.append(cleaned[i : end + len(tag)])
                i = end + len(tag)
            else:
                buf.append(ch)
                i += 1
        elif ch == ";":
            stmt = "".join(buf).strip()
            if stmt:
                statements.append(stmt)
            buf = []
            i += 1
        else:
            buf.append(ch)
            i += 1
    tail = "".join(buf).strip()
    if tail:
        statements.append(tail)
    return statements


def extract_ddl_objects(sql):
    """Map (kind, bare_name) -> list of normalized statement texts for DDL objects."""
    objects = {}
    for stmt in split_top_level_statements(sql):
        normalized = " ".join(stmt.split())
        idx_match = CREATE_INDEX_RE.search(stmt)
        if idx_match:
            if idx_match.group(2):
                key = ("index", bare_name(idx_match.group(2)))
            else:
                key = ("table", bare_name(idx_match.group(3)))
            objects.setdefault(key, []).append(normalized)
            continue
        match = DDL_CREATE_OBJECT_RE.search(stmt) or ALTER_DROP_OBJECT_RE.search(stmt)
        if not match:
            continue
        kind = " ".join(match.group(1).lower().split())
        name = bare_name(match.group(2))
        objects.setdefault((kind, name), []).append(normalized)
    return objects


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


def discover_changed_files(root, git_root, base_commit):
    """Find new/changed migrations and watched non-migration SQL files in root vs base_commit."""
    blobs = base_tree_blobs(git_root, base_commit)
    changed_migrations = []
    changed_sql = []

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
                changed_sql.append(rel)

    return changed_migrations, changed_sql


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
                tables.add(bare_name(created.group(1)))
    return tables


def check_large_table_indexes(changed_migrations, root):
    problems = []
    for rel in changed_migrations:
        sql = (root / rel).read_text(encoding="utf-8", errors="replace")
        cleaned = strip_sql_comments(sql)
        if CONCURRENT_DDL_RE.search(cleaned) and not is_sqlx_no_transaction(sql):
            problems.append(
                f"{rel}: [ban-concurrent-index-creation-in-transaction] CONCURRENTLY cannot run "
                "inside sqlx's default transaction; start the file at byte 0 with `-- no-transaction` "
                "(exact lowercase prefix required by sqlx)"
            )
        prior_tables = tables_created_before(root, rel)
        created_fresh_here = set()
        for stmt in split_top_level_statements(cleaned):
            for created in CREATE_TABLE_RE.finditer(stmt):
                table = bare_name(created.group(1))
                if table not in prior_tables:
                    created_fresh_here.add(table)
            for idx in CREATE_INDEX_RE.finditer(stmt):
                if idx.group(1):
                    continue
                table = bare_name(idx.group(3))
                if table in LARGE_TABLES and table not in created_fresh_here:
                    problems.append(
                        f"{rel}: [large-table-index-not-concurrent] CREATE INDEX on large table "
                        f"{table!r} without CONCURRENTLY blocks live writes; start a standalone "
                        "migration with `-- no-transaction` at byte 0 and use `CREATE INDEX CONCURRENTLY`"
                    )
    return problems


def check_unapplied_sql_files(changed_sql, changed_migrations, root, git_root, base_commit):
    problems = []
    if not changed_sql:
        return problems

    migration_bodies = []
    for rel in changed_migrations:
        text = strip_sql_comments((root / rel).read_text(encoding="utf-8", errors="replace"))
        if MIGRATION_DDL_VERB_RE.search(text):
            migration_bodies.append(text.lower())
    combined_migrations = "\n".join(migration_bodies)

    for rel in changed_sql:
        after_text = (root / rel).read_text(encoding="utf-8", errors="replace")
        before_text = read_base_file(git_root, base_commit, rel)
        before_objs = extract_ddl_objects(before_text)
        after_objs = extract_ddl_objects(after_text)

        changed_names = sorted({
            key[1]
            for key in (set(before_objs) | set(after_objs))
            if before_objs.get(key) != after_objs.get(key)
        })
        if not changed_names:
            before_norm = [" ".join(s.split()) for s in split_top_level_statements(before_text)]
            after_norm = [" ".join(s.split()) for s in split_top_level_statements(after_text)]
            if before_norm == after_norm:
                continue
            if not migration_bodies:
                problems.append(
                    f"{rel}: [unapplied-sql-file] changed SQL statements but no migration "
                    "in this change applies them; deploys do not run this file on existing databases "
                    "(add a migration following crates/cutover/migrations/0515_two_rank_web_views.sql)"
                )
            continue

        if not migration_bodies:
            listed = ", ".join(changed_names)
            problems.append(
                f"{rel}: [unapplied-sql-file] changed SQL definition(s) ({listed}) but no migration "
                "in this change applies them; deploys do not run this file on existing databases "
                "(add a migration following crates/cutover/migrations/0515_two_rank_web_views.sql)"
            )
            continue

        missing = [
            name
            for name in changed_names
            if not re.search(rf"\b{re.escape(name)}\b", combined_migrations)
        ]
        if missing:
            listed = ", ".join(missing)
            problems.append(
                f"{rel}: [unapplied-sql-file] changed SQL definition(s) ({listed}) are not applied "
                "by any migration in this change; deploys do not run this file on existing databases "
                "(see crates/cutover/migrations/0515_two_rank_web_views.sql)"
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


def _squawk_version_matches(binary):
    try:
        result = subprocess.run(
            [str(binary), "--version"],
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    return result.returncode == 0 and result.stdout.strip().startswith(f"squawk {SQUAWK_VERSION}")


def _sha256_file(path):
    hasher = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            hasher.update(chunk)
    return hasher.hexdigest()


def resolve_squawk():
    override = os.environ.get("SQUAWK_BIN", "").strip()
    if override:
        return override

    on_path = shutil.which("squawk")
    if on_path and _squawk_version_matches(on_path):
        return on_path

    key = _platform_key()
    if key not in SQUAWK_RELEASES:
        raise LintError(f"unsupported platform for squawk {SQUAWK_VERSION}: {key[0]}/{key[1]}")
    asset, expected_sha = SQUAWK_RELEASES[key]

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


def _run_squawk_batch(squawk_bin, config, rel_files, root, *, assume_in_tx):
    if not rel_files:
        return []
    cmd = [squawk_bin, "-c", str(config), "--reporter", "json"]
    if not assume_in_tx:
        cmd.append("--no-assume-in-transaction")
    cmd.extend(str(root / rel) for rel in rel_files)
    try:
        result = subprocess.run(
            cmd,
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
        findings = decode_json(raw)
    except (ValueError, RecursionError) as exc:
        raise LintError(f"invalid squawk JSON output: {exc}") from exc

    problems = []
    root_prefix = str(root.resolve()) + os.sep
    for item in findings:
        file_path = item.get("file", "")
        if file_path.startswith(root_prefix):
            file_path = file_path[len(root_prefix) :]
        line = item.get("line", 0)
        rule = item.get("rule_name", "squawk")
        msg = item.get("message", "").strip()
        help_text = (item.get("help") or "").strip()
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
    tx_files = []
    no_tx_files = []
    for rel in changed_migrations:
        sql = (root / rel).read_text(encoding="utf-8", errors="replace")
        if is_sqlx_no_transaction(sql):
            no_tx_files.append(rel)
        else:
            tx_files.append(rel)
    problems = _run_squawk_batch(squawk_bin, config, tx_files, root, assume_in_tx=True)
    problems.extend(_run_squawk_batch(squawk_bin, config, no_tx_files, root, assume_in_tx=False))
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
    problems.extend(check_unapplied_sql_files(changed_sql, changed_migrations, root, git_root, base_commit))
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
