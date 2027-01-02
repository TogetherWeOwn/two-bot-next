#!/usr/bin/env python3
"""Resolve the live production Worker commit from Cloudflare and run a check command.

usage: live_base_check.py --worker NAME [--known VERSION_ID=SHA ...]
                          [--pg DIR=LEDGER_JSON ...] -- COMMAND...

Queries the Cloudflare Workers deployments and versions APIs using
CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN to identify the serving Worker
version's 40-hex git commit SHA (with optional --known fallbacks for versions
created before commit stamping). Fails closed if the live version cannot be
resolved to a single valid commit present in git history, or if any --pg ledger
does not match its migration directory on disk. Substitutes {base} in COMMAND
and exits with COMMAND's status.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping, Sequence
import hashlib
import http.client
import os
from pathlib import Path
import re
import ssl
import subprocess
import sys
import urllib.parse
import urllib.request

import script_intake as intake

API_HOST = "api.cloudflare.com"
API_BASE = f"https://{API_HOST}/client/v4"
# api.cloudflare.com rejects urllib's default User-Agent on some edges.
USER_AGENT = "two-bot-next-live-base-check/1.0"
MAX_RESPONSE_BYTES = 2 * 1024 * 1024
HTTP_TIMEOUT_SECONDS = 30
GIT_TIMEOUT_SECONDS = 30

ACCOUNT_RE = re.compile(r"[0-9a-f]{32}")
TOKEN_RE = re.compile(r"[\x21-\x7e]{20,200}")
WORKER_RE = re.compile(r"[a-z0-9][a-z0-9-]{0,62}")
UUID_RE = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
SHA_RE = re.compile(r"[0-9a-f]{40}")
SHA384_RE = re.compile(r"[0-9a-f]{96}")
FILENAME_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]*\.sql")

HttpFetch = Callable[[urllib.request.Request, int], tuple[int, bytes]]


class LiveBaseError(Exception):
    """Fail-closed error carrying only non-sensitive context."""


def _default_fetch(request: urllib.request.Request, timeout: int) -> tuple[int, bytes]:
    parsed = urllib.parse.urlsplit(request.full_url)
    if parsed.scheme != "https" or parsed.hostname != API_HOST or parsed.port not in (None, 443):
        raise LiveBaseError("refusing request outside api.cloudflare.com")
    target = parsed.path if not parsed.query else f"{parsed.path}?{parsed.query}"
    headers = {key: value for key, value in request.header_items()}
    conn = http.client.HTTPSConnection(
        API_HOST,
        port=443,
        timeout=timeout,
        context=ssl.create_default_context(),
    )
    try:
        conn.request("GET", target, headers=headers)
        response = conn.getresponse()
        status = response.status
        if 300 <= status < 400:
            raise LiveBaseError("Cloudflare API returned an unexpected redirect")
        body = response.read(MAX_RESPONSE_BYTES + 1)
        if len(body) > MAX_RESPONSE_BYTES:
            raise LiveBaseError("Cloudflare API response exceeded size limit")
        return status, body
    except (http.client.HTTPException, TimeoutError, OSError):
        raise LiveBaseError("Cloudflare API request failed due to a transport error") from None
    finally:
        conn.close()


def _cf_api_get(
    account_id: str,
    token: str,
    path: str,
    *,
    fetch: HttpFetch = _default_fetch,
) -> intake.JsonObject:
    if not ACCOUNT_RE.fullmatch(account_id):
        raise LiveBaseError("CLOUDFLARE_ACCOUNT_ID must be a 32-character lowercase hex string")
    if not TOKEN_RE.fullmatch(token):
        raise LiveBaseError("CLOUDFLARE_API_TOKEN is missing or malformed")
    request = urllib.request.Request(
        f"{API_BASE}/accounts/{account_id}{path}",
        headers={
            "Authorization": f"Bearer {token}",
            "Cache-Control": "no-cache",
            "User-Agent": USER_AGENT,
        },
        method="GET",
    )
    status, body = fetch(request, HTTP_TIMEOUT_SECONDS)
    if status != 200:
        raise LiveBaseError(f"Cloudflare API request failed with HTTP {status}")
    try:
        parsed = intake.parse_json(body)
    except (ValueError, UnicodeError, RecursionError):
        raise LiveBaseError("Cloudflare API returned invalid JSON") from None
    envelope = intake.expect_object(parsed, label="Cloudflare API response", error=LiveBaseError)
    if not intake.require_bool(envelope, "success", label="Cloudflare API response", error=LiveBaseError):
        raise LiveBaseError("Cloudflare API reported success=false")
    return intake.require_object(envelope, "result", label="Cloudflare API response", error=LiveBaseError)


def resolve_serving_version(
    account_id: str,
    token: str,
    worker: str,
    *,
    fetch: HttpFetch = _default_fetch,
) -> str:
    if not WORKER_RE.fullmatch(worker):
        raise LiveBaseError(f"invalid worker name: {worker!r}")
    data = _cf_api_get(account_id, token, f"/workers/scripts/{worker}/deployments", fetch=fetch)
    deployments = intake.require_list(data, "deployments", label="deployments result", error=LiveBaseError)
    if not deployments:
        raise LiveBaseError(f"worker {worker!r} has no deployments")
    active = intake.expect_object(deployments[0], label="deployments[0]", error=LiveBaseError)
    versions = intake.require_list(active, "versions", label="deployments[0]", error=LiveBaseError)
    if len(versions) != 1:
        raise LiveBaseError(f"worker {worker!r} active deployment does not route to a single version")
    entry = intake.expect_object(versions[0], label="deployments[0].versions[0]", error=LiveBaseError)
    percentage = intake.require_field(entry, "percentage", label="deployments[0].versions[0]", error=LiveBaseError)
    if isinstance(percentage, bool) or not isinstance(percentage, (int, float)) or percentage != 100:
        raise LiveBaseError(f"worker {worker!r} active version does not serve 100% of traffic")
    version_id = intake.require_str(entry, "version_id", label="deployments[0].versions[0]", error=LiveBaseError)
    if not UUID_RE.fullmatch(version_id):
        raise LiveBaseError("active Worker version_id is not a valid UUID")
    return version_id


def _add_sha_candidate(candidates: set[str], value: intake.JsonValue) -> None:
    if isinstance(value, str) and SHA_RE.fullmatch(value):
        candidates.add(value)


def extract_version_sha(version_obj: intake.JsonObject, version_id: str) -> str | None:
    actual_id = intake.require_str(version_obj, "id", label="version result", error=LiveBaseError)
    if actual_id != version_id:
        raise LiveBaseError("Cloudflare version detail id did not match the requested version")
    candidates: set[str] = set()
    annotations = intake.optional_object(version_obj, "annotations", label="version result", error=LiveBaseError)
    if annotations is not None:
        _add_sha_candidate(candidates, intake.optional_value(annotations, "workers/tag"))
        _add_sha_candidate(candidates, intake.optional_value(annotations, "workers/message"))
    metadata = intake.optional_object(version_obj, "metadata", label="version result", error=LiveBaseError)
    if metadata is not None:
        _add_sha_candidate(candidates, intake.optional_value(metadata, "tag"))
        _add_sha_candidate(candidates, intake.optional_value(metadata, "message"))
    resources = intake.optional_object(version_obj, "resources", label="version result", error=LiveBaseError)
    if resources is not None and intake.has_field(resources, "bindings"):
        bindings = intake.require_list(resources, "bindings", label="version result.resources", error=LiveBaseError)
        for index, raw_binding in enumerate(bindings):
            binding = intake.expect_object(
                raw_binding, label=f"version result.resources.bindings[{index}]", error=LiveBaseError
            )
            if (
                intake.optional_str(binding, "name", label="binding", error=LiveBaseError) == "RELEASE_SHA"
                and intake.optional_str(binding, "type", label="binding", error=LiveBaseError) == "plain_text"
            ):
                _add_sha_candidate(candidates, intake.optional_value(binding, "text"))
    if len(candidates) > 1:
        raise LiveBaseError(f"Worker version {version_id} carries conflicting commit SHAs")
    return next(iter(candidates), None)


def resolve_base_sha(
    account_id: str,
    token: str,
    worker: str,
    known: Mapping[str, str],
    *,
    fetch: HttpFetch = _default_fetch,
) -> tuple[str, str]:
    version_id = resolve_serving_version(account_id, token, worker, fetch=fetch)
    version_obj = _cf_api_get(
        account_id,
        token,
        f"/workers/scripts/{worker}/versions/{version_id}",
        fetch=fetch,
    )
    api_sha = extract_version_sha(version_obj, version_id)
    known_sha = known.get(version_id)
    if api_sha is not None and known_sha is not None and api_sha != known_sha:
        raise LiveBaseError(f"Worker version {version_id} SHA {api_sha} disagrees with --known {known_sha}")
    resolved = api_sha if api_sha is not None else known_sha
    if resolved is None:
        raise LiveBaseError(f"Worker version {version_id} has no commit SHA marker and is not listed in --known")
    if not SHA_RE.fullmatch(resolved):
        raise LiveBaseError(f"resolved commit SHA for version {version_id} is not a 40-hex commit SHA")
    return version_id, resolved


def verify_commit_exists(sha: str, *, cwd: Path | None = None) -> None:
    if not SHA_RE.fullmatch(sha):
        raise LiveBaseError("resolved base is not a valid 40-hex commit SHA")
    try:
        done = subprocess.run(
            ["git", "cat-file", "-e", f"{sha}^{{commit}}"],
            cwd=cwd,
            capture_output=True,
            text=True,
            check=False,
            timeout=GIT_TIMEOUT_SECONDS,
        )
    except (OSError, subprocess.TimeoutExpired):
        raise LiveBaseError(f"failed to check git commit {sha}") from None
    if done.returncode != 0:
        raise LiveBaseError(f"live commit {sha} is not present in git history")


def validate_pg_ledger(migration_dir: Path, ledger_path: Path) -> None:
    if not migration_dir.is_dir():
        raise LiveBaseError(f"migration directory does not exist: {migration_dir}")
    if not ledger_path.is_file():
        raise LiveBaseError(f"ledger file does not exist: {ledger_path}")
    try:
        raw = ledger_path.read_text(encoding="utf-8")
        doc = intake.expect_object(intake.parse_json(raw), label=str(ledger_path), error=LiveBaseError)
    except (OSError, ValueError, UnicodeError, RecursionError) as exc:
        raise LiveBaseError(f"invalid ledger {ledger_path}: {exc}") from None
    label = str(ledger_path)
    if intake.require_str(doc, "runner", label=label, error=LiveBaseError) != "sqlx":
        raise LiveBaseError(f"{label}.runner must be 'sqlx'")
    applied_items = intake.require_list(doc, "applied", label=label, error=LiveBaseError)
    pending_items = intake.require_list(doc, "pending", label=label, error=LiveBaseError)
    seen_applied: set[str] = set()
    for index, raw_row in enumerate(applied_items):
        row = intake.expect_list(raw_row, label=f"{label}.applied[{index}]", error=LiveBaseError)
        if len(row) != 2:
            raise LiveBaseError(f"{label}.applied[{index}] must be a [filename, sha384] pair")
        filename, sha384 = row
        if not isinstance(filename, str) or not FILENAME_RE.fullmatch(filename):
            raise LiveBaseError(f"{label}.applied[{index}][0] must be a migration filename")
        if filename in seen_applied:
            raise LiveBaseError(f"{label}.applied duplicates {filename}")
        if not isinstance(sha384, str) or not SHA384_RE.fullmatch(sha384):
            raise LiveBaseError(f"{label}.applied[{index}][1] must be a 96-hex SHA-384 digest")
        sql_path = migration_dir / filename
        if not sql_path.is_file():
            raise LiveBaseError(f"applied migration missing from {migration_dir}: {filename}")
        actual = hashlib.sha384(sql_path.read_bytes()).hexdigest()
        if actual != sha384:
            raise LiveBaseError(f"applied migration checksum mismatch: {filename}")
        seen_applied.add(filename)
    seen_pending: set[str] = set()
    for index, filename in enumerate(pending_items):
        if not isinstance(filename, str) or not FILENAME_RE.fullmatch(filename):
            raise LiveBaseError(f"{label}.pending[{index}] must be a migration filename")
        if filename in seen_pending:
            raise LiveBaseError(f"{label}.pending duplicates {filename}")
        if filename in seen_applied:
            raise LiveBaseError(f"{label}.pending lists already-applied migration {filename}")
        if not (migration_dir / filename).is_file():
            raise LiveBaseError(f"pending migration missing from {migration_dir}: {filename}")
        seen_pending.add(filename)


def _parse_known(items: Sequence[str]) -> dict[str, str]:
    known: dict[str, str] = {}
    for item in items:
        version_id, sep, sha = item.partition("=")
        if not sep or not UUID_RE.fullmatch(version_id) or not SHA_RE.fullmatch(sha):
            raise LiveBaseError(f"invalid --known mapping (expected <uuid>=<40-hex-sha>): {item!r}")
        if version_id in known and known[version_id] != sha:
            raise LiveBaseError(f"conflicting --known entries for version {version_id}")
        known[version_id] = sha
    return known


def _parse_pg(items: Sequence[str]) -> list[tuple[Path, Path]]:
    pairs: list[tuple[Path, Path]] = []
    for item in items:
        dir_text, sep, ledger_text = item.partition("=")
        if not sep or not dir_text or not ledger_text:
            raise LiveBaseError(f"invalid --pg mapping (expected <dir>=<ledger.json>): {item!r}")
        pairs.append((Path(dir_text), Path(ledger_text)))
    return pairs


def parse_args(argv: Sequence[str]) -> tuple[str, dict[str, str], list[tuple[Path, Path]], list[str]]:
    if "--" not in argv:
        raise LiveBaseError("expected `-- <command...>`")
    split = argv.index("--")
    option_args = list(argv[:split])
    command = list(argv[split + 1 :])
    if not command:
        raise LiveBaseError("command after `--` must not be empty")
    worker: str | None = None
    known_items: list[str] = []
    pg_items: list[str] = []
    index = 0
    while index < len(option_args):
        token = option_args[index]
        name, has_eq, inline = token.partition("=")
        if name not in ("--worker", "--known", "--pg"):
            raise LiveBaseError(f"unknown option: {token!r}")
        if has_eq:
            value = inline
            index += 1
        elif index + 1 < len(option_args):
            value = option_args[index + 1]
            index += 2
        else:
            raise LiveBaseError(f"missing value for {name}")
        if name == "--worker":
            if worker is not None:
                raise LiveBaseError("--worker may only be passed once")
            worker = value
        elif name == "--known":
            known_items.append(value)
        else:
            pg_items.append(value)
    if worker is None or not WORKER_RE.fullmatch(worker):
        raise LiveBaseError(f"invalid or missing --worker: {worker!r}")
    return worker, _parse_known(known_items), _parse_pg(pg_items), command


def main(
    argv: Sequence[str] | None = None,
    *,
    env: Mapping[str, str] | None = None,
    fetch: HttpFetch = _default_fetch,
) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    environ = os.environ if env is None else env
    worker, known, pg_pairs, command = parse_args(args)
    account_id = environ.get("CLOUDFLARE_ACCOUNT_ID", "")
    token = environ.get("CLOUDFLARE_API_TOKEN", "")
    version_id, base_sha = resolve_base_sha(account_id, token, worker, known, fetch=fetch)
    verify_commit_exists(base_sha)
    for migration_dir, ledger_path in pg_pairs:
        validate_pg_ledger(migration_dir, ledger_path)
    expanded = [part.replace("{base}", base_sha) for part in command]
    print(f"live-base: worker={worker} version={version_id} base={base_sha}", file=sys.stderr)
    done = subprocess.run(expanded, check=False)
    return done.returncode


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except LiveBaseError as exc:
        sys.exit(f"::error::{exc}")
