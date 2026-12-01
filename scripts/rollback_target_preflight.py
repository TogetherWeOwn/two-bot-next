#!/usr/bin/env python3
"""Refuse a production promotion that has no valid rollback target.

Runs inside the deploy-production `production` job after the pre-deploy
snapshot and before anything is mutated. A promotion is only as safe as the
rollback behind it, so this preflight proves the rollback target exists and
still fits the candidate's schema before the deploy:

1. The snapshot names a complete provenance receipt: a previous serving
   Worker version, the Git SHA it was deployed from, and its container image
   digest. A first deploy, an unstamped version or a split-traffic state has
   no receipt and refuses.
2. Live Cloudflare state still binds that receipt, with reads only: the
   snapshotted rollout still names the image, the version was deployed from
   the SHA and served 100% before, and the image came from a converged
   rollout (`worker_container_rollback.validate_receipt_against_live`, the
   same check a rollback runs before any restore POST).
3. The image digest still resolves in the registry (`docker manifest
   inspect` with a 15-minute pull-only credential), so a restore cannot fail
   on a garbage-collected image.
4. No migration added between the serving SHA and the candidate is
   backward-incompatible: the serving build must run against the candidate's
   schema after a rollback (a Worker rollback never undoes schema). A
   statement that drops or renames an object, changes a column type, adds a
   NOT NULL constraint (or a NOT NULL column without a default), drops a
   default, truncates, deletes all rows or revokes refuses, unless the file
   carries a reviewed
   `-- rollback-compatible: <reason>` line or the exact revocation is
   reviewed and bound to the immutable migration bytes below. A rewritten or
   deleted migration always refuses. The serving SHA must be an ancestor of
   the candidate.

Evidence carries allowlisted IDs, file names and fixed-vocabulary codes only:
never SQL text, API bodies or credentials. Exit 0 passes, 1 refuses.

Usage (from the `production` job, working directory `wrangler`):
  python3 ../tooling/scripts/rollback_target_preflight.py \\
      --snapshot "$RUNNER_TEMP/production-rollback-snapshot.json" \\
      --sha "$SHA" --repo .. --out "$RUNNER_TEMP/production-rollback-preflight.json"
"""

import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
# Same E402-safe convention as the other scripts/ tools.
import staging_rollout as base
import worker_container_rollback as wcr

from script_intake import decode_legacy_json

GateError = base.GateError
require = base.require

VARIANT = "production"
WORKER = wcr.WORKERS[VARIANT]
APPLICATION = wcr.APPLICATIONS[VARIANT]
REGISTRY_HOST = "registry.cloudflare.com"
SNAPSHOT_MAX_BYTES = 65536
GIT_TIMEOUT_SECONDS = 30
COMMAND_TIMEOUT_SECONDS = 120
COMMAND_OUTPUT_CAP = 1024 * 1024
MIGRATION = re.compile(r"crates/[a-z0-9_-]+/migrations/[0-9]{4}_[a-z][a-z0-9_]*\.sql")
# 0504 creates this trigger function before removing its default PUBLIC grant.
# The prior writer takes its own table locks and never requests the new locks.
# Keep the SQLx checksum intact and admit only this statement at this digest.
REVIEWED_NEW_FUNCTION_REVOKES = {
    ("crates/cutover/migrations/0504_gateway_funnel_table_locks.sql",
     "2366b22deb38ab114cc5656859756925961ede51acfe480c349ee091fde9582a"):
        "REVOKE ALL ON FUNCTION gateway_lock_funnel_tables() FROM PUBLIC",
}
# A reviewed exception: the author states why the serving build still runs
# against this schema. At least a short sentence, never an empty marker.
# The reason must stay on the marker's own line: \s would also span the
# newline, letting an empty marker claim the next statement as its reason.
# It must start and end with a non-space character, so padding cannot fake
# the ten-character minimum; trailing spaces after the reason are allowed.
OVERRIDE = re.compile(r"^--[ \t]*rollback-compatible:[ \t]*(\S[^\r\n]{8,}\S)[ \t]*\r?$", re.MULTILINE)
# Statements the previous build cannot survive after a rollback, matched on
# lexed SQL (comments removed, literals and quoted identifiers blanked). The
# code names the first match. PostgreSQL keywords that may be omitted
# (`COLUMN` in ALTER TABLE actions) are optional here too.
INCOMPATIBLE = (
    ("rename", re.compile(r"\bRENAME\b", re.I)),
    ("column_type_change", re.compile(r"\bALTER\s+(?:COLUMN\s+)?\S+\s+(?:SET\s+DATA\s+)?TYPE\b", re.I)),
    ("set_not_null", re.compile(r"\bSET\s+NOT\s+NULL\b", re.I)),
    ("drop_default", re.compile(r"\bDROP\s+DEFAULT\b", re.I)),
    ("truncate", re.compile(r"\bTRUNCATE\b", re.I)),
    # An unqualified DELETE empties the table like TRUNCATE. It is judged by
    # _unqualified_delete (not a single regex): only a WHERE in the DELETE's
    # own scope waives it, so a WHERE in a preceding CTE, an outer query or
    # a RETURNING subquery does not excuse it. None marks the function entry.
    ("delete_all_rows", None),
    ("revoke", re.compile(r"\bREVOKE\b", re.I)),
)
DELETE_FROM = re.compile(r"\bDELETE\s+FROM\b", re.I)
# Tokens that bound a DELETE's own scope: leaving its parenthesis, another
# DELETE at the same depth, or a set operation means no own WHERE follows.
_DELETE_SCOPE_TOKEN = re.compile(
    r"(?P<open>\()|(?P<close>\))|(?P<where>\bWHERE\b)|(?P<delete>\bDELETE\s+FROM\b)"
    r"|(?P<setop>\bUNION\b|\bEXCEPT\b|\bINTERSECT\b)", re.I)


def _unqualified_delete(statement):
    """Whether some DELETE FROM in the statement has no WHERE of its own.

    Runs on lexed SQL, so comments, literals and quoted identifiers are
    already blanked. Parenthesis depth keeps a WHERE in a preceding CTE, an
    outer query or a RETURNING subquery from waiving the DELETE.
    """
    for match in DELETE_FROM.finditer(statement):
        base = statement.count("(", 0, match.start()) - statement.count(")", 0, match.start())
        depth = base
        for token in _DELETE_SCOPE_TOKEN.finditer(statement, match.end()):
            kind = token.lastgroup
            if kind == "open":
                depth += 1
            elif kind == "close":
                depth -= 1
                if depth < base:
                    return True
            elif depth != base:
                continue
            elif kind == "where":
                break
            else:
                # Another DELETE or a set operation at the DELETE's own
                # depth: its own scope ended with no WHERE (fail closed).
                return True
        else:
            return True
    return False
# A top-level DROP is safe only for an index; anything else (table, type,
# view, function, trigger, policy, ...) refuses conservatively.
TOP_LEVEL_DROP = re.compile(r"(?:^|\b(?:BEGIN|THEN|ELSE|LOOP|DO)\s+)DROP\s+(?!INDEX\b)", re.I)
# CREATE TRIGGER ... BEFORE|AFTER|INSTEAD OF <events> ON: TRUNCATE here names
# a trigger event, not an executed truncate, so incompatible_code blanks it
# before judging (a WHEN clause or EXECUTE FUNCTION target cannot truncate).
TRIGGER_HEAD = re.compile(
    r"(^\s*CREATE\s+(?:OR\s+REPLACE\s+)?(?:TEMP\s+|TEMPORARY\s+)?TRIGGER\s+\S+\s+"
    r"(?:BEFORE|AFTER|INSTEAD\s+OF)\s+)(.*?)(\s+ON\b)", re.I | re.S)
TRIGGER_EVENT_TRUNCATE = re.compile(r"\bTRUNCATE\b", re.I)
ALTER_TABLE = re.compile(r"\bALTER\s+TABLE\b", re.I)
# ALTER TABLE actions: DROP [COLUMN] <name> removes a column; dropping a
# constraint, NOT NULL, identity or expression only loosens the schema.
DROP_COLUMN = re.compile(r"^DROP\s+(?!CONSTRAINT\b|NOT\s+NULL\b|DEFAULT\b|IDENTITY\b|EXPRESSION\b)", re.I)
# ADD [COLUMN] adds a column unless it adds a table constraint.
ADD_COLUMN = re.compile(r"^ADD\s+(?!CONSTRAINT\b|PRIMARY\b|UNIQUE\b|CHECK\b|FOREIGN\b|EXCLUDE\b)", re.I)
NOT_NULL = re.compile(r"\bNOT\s+NULL\b", re.I)
DEFAULT = re.compile(r"\bDEFAULT\b", re.I)
DOLLAR_TAG = re.compile(r"\$[A-Za-z_]*\$")


# An unterminated literal, comment or dollar-quoted body blanks the rest:
# incompatible_code refuses on this sentinel (fail closed), never passing a
# migration whose text could not be fully judged.
UNTERMINATED = chr(0)


def is_escape_string(sql, i):
    """Whether the quote at `i` opens a PostgreSQL E'...' escape string."""
    return (sql[i] == "'" and i > 0 and sql[i - 1] in "Ee"
            and (i < 2 or (not sql[i - 2].isalnum() and sql[i - 2] != "_")))


def lex(sql):
    """SQL with comments removed and literals/quoted identifiers blanked.

    One left-to-right pass, so a `--` inside a string never hides the
    statement after it and a `;` inside a literal never splits a statement.
    Handles '...' (with '' escapes), E'...' (with backslash escapes),
    "...", -- and /* */. A $tag$ body is lexed recursively and spliced
    back in, so a DO block that runs one still refuses on a DROP inside;
    an apostrophe that leaves a body (or any literal) unterminated blanks
    the rest with UNTERMINATED, which refuses fail-closed.
    """
    out, i, n = [], 0, len(sql)
    while i < n:
        char = sql[i]
        if sql.startswith("--", i):
            end = sql.find("\n", i)
            i = n if end < 0 else end
            out.append(" ")
        elif sql.startswith("/*", i):
            end = sql.find("*/", i + 2)
            if end < 0:
                out.append(UNTERMINATED)
                i = n
            else:
                i = end + 2
                out.append(" ")
        elif char in "'\"":
            escape = is_escape_string(sql, i)
            j, closed = i + 1, False
            while j < n:
                if escape and sql[j] == "\\":
                    j += 2
                    continue
                if sql[j] == char:
                    if j + 1 < n and sql[j + 1] == char:
                        j += 2
                        continue
                    closed = True
                    break
                j += 1
            if not closed:
                out.append(UNTERMINATED)
                i = n
            else:
                i = j + 1
                out.append(" '' " if char == "'" else " q ")
        elif char == "$" and DOLLAR_TAG.match(sql, i):
            # Dollar-quoted bodies stay visible: a DO block runs them, so a
            # DROP inside one must still refuse (a function body that only
            # defines one is a reviewed rollback-compatible exception).
            # The body is lexed recursively, so an apostrophe that starts a
            # literal the body never closes refuses instead of swallowing
            # the statements after the body.
            tag = DOLLAR_TAG.match(sql, i).group(0)
            close = sql.find(tag, i + len(tag))
            if close < 0:
                out.append(UNTERMINATED)
                i = n
            else:
                out.append(" " + lex(sql[i + len(tag):close]) + " ")
                i = close + len(tag)
        else:
            out.append(char)
            i += 1
    return "".join(out)


def statements(sql):
    """Lexed statements, whitespace-normalized."""
    return [" ".join(part.split()) for part in lex(sql).split(";") if part.strip()]


def actions(statement):
    """The comma-separated actions of an ALTER TABLE statement (top level only)."""
    # The relation name may be schema-qualified (public.t, or "public"."t"
    # which lexes to q . q): consume the optional qualifier so the first
    # action is never mistaken for the table name. Neither part may absorb
    # the dot: with \S+, `public. q` (from public."t") matched `public.`
    # and left `q` in front of the first action, hiding DROP/ADD COLUMN.
    body = re.sub(r"^ALTER\s+TABLE\s+(?:IF\s+EXISTS\s+)?(?:ONLY\s+)?"
                  r"[^\s.]+(?:\s*\.\s*[^\s.]+)?\s*", "", statement, flags=re.I)
    parts, depth, current = [], 0, []
    for char in body:
        depth += char == "("
        depth -= char == ")"
        if char == "," and depth == 0:
            parts.append("".join(current).strip())
            current = []
        else:
            current.append(char)
    parts.append("".join(current).strip())
    return [part for part in parts if part]


def without_trigger_events(statement):
    """A CREATE TRIGGER statement with TRUNCATE blanked from its event clause."""
    def blank(match):
        return match.group(1) + TRIGGER_EVENT_TRUNCATE.sub("EVENT", match.group(2)) + match.group(3)
    return TRIGGER_HEAD.sub(blank, statement, count=1)


def incompatible_code(sql, *, reviewed_revoke=None):
    """The first backward-incompatible statement's code, or None."""
    if UNTERMINATED in lex(sql):
        return "unparseable_migration"
    for statement in statements(sql):
        statement = without_trigger_events(statement)
        if TOP_LEVEL_DROP.search(statement):
            return "drop_object"
        for code, pattern in INCOMPATIBLE:
            if pattern is None:
                if code == "delete_all_rows" and _unqualified_delete(statement):
                    return code
            elif pattern.search(statement):
                if code == "revoke" and statement == reviewed_revoke:
                    continue
                return code
        for alter in ALTER_TABLE.finditer(statement):
            for action in actions(statement[alter.start():]):
                if DROP_COLUMN.search(action):
                    return "drop_object"
                if ADD_COLUMN.search(action) and NOT_NULL.search(action) and not DEFAULT.search(action):
                    return "add_not_null_column_without_default"
    return None


def git(repo, *args):
    try:
        return subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True,
                              timeout=GIT_TIMEOUT_SECONDS).stdout
    except (OSError, subprocess.SubprocessError):
        raise GateError("git_read_failed") from None


def migration_findings(repo, serving_sha, sha, git_fn=git):
    """(checked, refusals) for migrations between the serving SHA and the candidate."""
    try:
        git_fn(repo, "merge-base", "--is-ancestor", serving_sha, sha)
    except GateError:
        raise GateError("rollback_target_not_ancestor") from None
    raw = git_fn(repo, "diff", "--name-status", "--no-renames", "-z", serving_sha, sha, "--", "crates")
    fields = raw.decode("utf-8", "replace").split("\0")
    checked, refusals = [], []
    for status, path in zip(fields[0::2], fields[1::2]):
        if not MIGRATION.fullmatch(path):
            continue
        name = path.rsplit("/", 1)[-1]
        if status != "A":
            # The checksum lock already forbids this; a rollback across a
            # rewritten history is never proven compatible.
            refusals.append({"migration": name, "code": "migration_rewritten"})
            continue
        source = git_fn(repo, "show", f"{sha}:{path}")
        sql = source.decode("utf-8", "replace")
        checked.append(name)
        reviewed_revoke = REVIEWED_NEW_FUNCTION_REVOKES.get((path, sha256(source).hexdigest()))
        code = incompatible_code(sql, reviewed_revoke=reviewed_revoke)
        # A marker vouches only for statements the lexer could read. An
        # unreadable migration never passes (docs/migrations.md), so the
        # marker must not waive unparseable_migration.
        if code is not None and (code == "unparseable_migration" or not OVERRIDE.search(sql)):
            refusals.append({"migration": name, "code": code})
    return checked, refusals


def load_receipt(path):
    """The snapshot's complete provenance receipt, or a refusal."""
    try:
        raw = Path(path).read_bytes()
    except OSError:
        raise GateError("snapshot_unreadable") from None
    require(len(raw) <= SNAPSHOT_MAX_BYTES, "snapshot_too_large")
    try:
        snapshot = decode_legacy_json(raw.decode("utf-8"), object_pairs_hook=wcr._reject_duplicate_keys)
    except (ValueError, UnicodeDecodeError):
        raise GateError("snapshot_unreadable") from None
    require(isinstance(snapshot, dict), "snapshot_unreadable")
    require(snapshot.get("has_previous") is True, "no_rollback_target")
    require(snapshot.get("provenance_complete") is True, "rollback_target_unstamped")
    require(snapshot.get("worker") == WORKER and snapshot.get("application") == APPLICATION,
            "snapshot_identity_mismatch")
    try:
        receipt = wcr.ProvenanceReceipt(WORKER, APPLICATION, snapshot.get("serving_version"),
                                        snapshot.get("serving_sha"), snapshot.get("serving_image"))
    except GateError:
        raise GateError("rollback_target_incomplete") from None
    return snapshot, receipt


def validate_live(client, snapshot, receipt):
    """Bind the receipt to Cloudflare with reads only (the rollback's own check)."""
    rollout = base.identifier(snapshot.get("serving_rollout_id"))
    row = base.mapping(client.api(
        f"/containers/applications/{base.identifier(snapshot.get('application_id'))}"
        f"/rollouts/{rollout}"))
    require(row.get("id") == rollout, "rollout_identity_drift")
    require(wcr.rollout_image(row, APPLICATION) == receipt.image, "provenance_mismatch", "member=image")
    wcr.validate_receipt_against_live(client, receipt)


def command(argv, env=None, input_bytes=None, *, cwd=None):
    try:
        result = subprocess.run(argv, check=True, capture_output=True, env=env, input=input_bytes, cwd=cwd,
                                timeout=COMMAND_TIMEOUT_SECONDS)
    except (OSError, subprocess.SubprocessError):
        raise GateError("registry_command_failed") from None
    require(len(result.stdout) <= COMMAND_OUTPUT_CAP, "registry_output_too_large")
    return result.stdout


def image_in_registry(image, account, run=command):
    """Raise unless the registry still serves the image's manifest by digest."""
    require(image.split("/", 2)[1] == account, "rollback_image_wrong_account")
    try:
        creds = decode_legacy_json(run(
            ["npx", "--no-install", "wrangler", "containers", "registries", "credentials",
             REGISTRY_HOST, "--pull", "--expiration-minutes", "15", "--json"]).decode("utf-8"),
            object_pairs_hook=wcr._reject_duplicate_keys)
    except (ValueError, UnicodeDecodeError):
        raise GateError("registry_authentication_refused") from None
    require(isinstance(creds, dict) and creds.get("account_id") == account
            and creds.get("registry_host") == REGISTRY_HOST
            and isinstance(creds.get("username"), str)
            and re.fullmatch(r"[A-Za-z0-9_.-]{1,128}", creds["username"]) is not None
            and isinstance(creds.get("password"), str) and 0 < len(creds["password"]) <= 4096,
            "registry_authentication_refused")
    with tempfile.TemporaryDirectory(prefix="rollback-preflight-docker-") as docker_config:
        env = dict(os.environ, DOCKER_CONFIG=docker_config)
        run(["docker", "login", "--password-stdin", "--username", creds["username"], REGISTRY_HOST],
            env=env, input_bytes=creds["password"].encode())
        # A by-digest fetch is content-addressed: the client verifies the
        # bytes against the digest, so a parsed answer proves the image is
        # still stored. A missing manifest exits non-zero.
        try:
            manifest = decode_legacy_json(run(["docker", "manifest", "inspect", image], env=env).decode("utf-8"))
        except (GateError, ValueError, UnicodeDecodeError):
            raise GateError("rollback_image_missing") from None
    require(isinstance(manifest, dict) and manifest.get("schemaVersion") == 2, "rollback_image_missing")


def preflight(args, *, client, git_fn=git, registry=image_in_registry, account=""):
    snapshot, receipt = load_receipt(args.snapshot)
    require(wcr.SHA.fullmatch(args.sha or ""), "invalid_candidate_sha")
    validate_live(client, snapshot, receipt)
    registry(receipt.image, account)
    checked, refusals = migration_findings(args.repo, receipt.sha, args.sha, git_fn)
    evidence = {
        "candidate_sha": args.sha,
        "rollback_version": receipt.version,
        "rollback_sha": receipt.sha,
        "rollback_image": receipt.image,
        "migrations_checked": checked,
        "migration_refusals": refusals,
        "verdict": "fail" if refusals else "pass",
        "code": "backward_incompatible_migration" if refusals else "rollback_target_valid",
    }
    return evidence


def main(argv=None, *, environ=None, client_factory=wcr.RollbackClient, git_fn=git,
         registry=image_in_registry):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--snapshot", required=True)
    parser.add_argument("--sha", required=True, help="candidate SHA being promoted")
    parser.add_argument("--repo", default=".", help="checkout holding both SHAs")
    parser.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    env = os.environ if environ is None else environ
    try:
        account = env.get("CLOUDFLARE_ACCOUNT_ID", "")
        client = client_factory(account, env.get("CLOUDFLARE_API_TOKEN"))
        evidence = preflight(args, client=client, git_fn=git_fn, registry=registry, account=account)
    except GateError as error:
        evidence = {"candidate_sha": args.sha if wcr.SHA.fullmatch(args.sha or "") else None,
                    "verdict": "fail", "code": str(error)}
    Path(args.out).write_text(json.dumps(evidence, indent=2, sort_keys=True) + "\n")
    print("rollback target preflight: " + json.dumps(evidence, sort_keys=True))
    summary = env.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as handle:
            if evidence["verdict"] == "pass":
                handle.write(f"- Rollback target: Worker `{evidence['rollback_version']}`, "
                             f"image `{evidence['rollback_image']}`, sha `{evidence['rollback_sha']}` "
                             f"(live, in the registry; {len(evidence['migrations_checked'])} "
                             "migration(s) since it, none backward-incompatible)\n")
            else:
                handle.write(f"- Rollback target preflight refused: `{evidence['code']}`\n")
    if evidence["verdict"] != "pass":
        print(f"::error::Refusing promotion: no valid rollback target ({evidence['code']})")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
