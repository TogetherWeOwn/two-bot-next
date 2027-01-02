#!/usr/bin/env python3
"""Look once for missed server removals in TWO Staging and let only a `clear` reading pass.

`guard` runs without secrets: the dispatch must be current main, and the Environment must need the
approval of someone who did not start the run. `check` runs inside that Environment. Before the command
may read, both logins must point at the pinned staging database, and the one that reads it must pass
sql/verify_read_only_login.sql. Both programs that use that login start in read-only transactions. Only the
command talks to Discord, through the bot's send lane and a second login that can do nothing else. It stops
at a server that is not declared, whether the bot is in it or the database holds its data. A clear reading
does not cover member deletion requests, so success never clears anything on its own.

Logs of this repository are public. The only output is one fixed line: nothing the database, Discord
or the command said is ever printed, errors included. Exit 0 means what FOUND_NONE says and no more.
See docs/runbook.md, "Staging check for servers the bot left".
"""
from datetime import datetime, timedelta, timezone
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib
from urllib.parse import quote, unquote, urlsplit

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
from production_ownership_status import REPO, github_get, verify_dispatch
from runtime_database_access import target_of
from script_intake import decode_json
from staging_rollout import GateError, decode, mapping, number, sequence

ENVIRONMENT = "staging-absence-check"
# runtime_database_access.target_of(host, 5432, database, branch) of the staging database. Reviewed
# here so that no Environment setting can aim this check at another database. Empty means turned off.
STAGING_TARGET = ""
FOUND_NONE = ("no missed server removal found in this one reading. "
              "Member deletion requests were not checked. This is not clearance.")
MAX_BYTES = 256 * 1024
SKEW = timedelta(minutes=1)
# Each transaction of psql and of the command starts read-only, whatever the login could do. The login check
# refuses when the server did not apply this. The command turns it off for its send lane login alone.
READ_ONLY = {"PGOPTIONS": "-c default_transaction_read_only=on"}
SNOWFLAKE = re.compile(r"[1-9][0-9]{16,19}")
REPORT = {"report", "target", "source_sha", "as_of", "state", "findings", "kept_after_purge", "queue_access", "reasons"}
QUEUE_ACCESS = {"runtime_group_now", "runtime_group_since", "migration_started_at"}


class Refused(Exception):
    """Carries a fixed word, never a value that was read."""


def require(condition, word):
    if not condition:
        raise Refused(word)


def independent(rules):
    """Exactly one rule, naming people, that does not let whoever started the run approve it. Nobody here can see who is in a team."""
    asked = [rule for rule in rules if rule.get("type") == "required_reviewers"]
    if len(asked) != 1 or asked[0].get("prevent_self_review") is not True:
        return False
    reviewers = [mapping(row) for row in sequence(asked[0].get("reviewers"))]
    return bool(reviewers) and all(row.get("type") == "User" and number(mapping(row.get("reviewer")).get("id")) for row in reviewers)


def guard(env):
    verify_dispatch(env, decode(Path(env["GITHUB_EVENT_PATH"]).read_bytes()), github_get)
    require(env.get("GITHUB_REF_PROTECTED") == "true", "main_not_protected")
    settings = github_get(f"environments/{ENVIRONMENT}")
    branches = github_get(f"environments/{ENVIRONMENT}/deployment-branch-policies?per_page=2")
    policy = mapping(settings.get("deployment_branch_policy"))
    rules = [mapping(rule) for rule in sequence(settings.get("protection_rules"))]
    main_only = [(mapping(row).get("type", "branch"), row.get("name")) for row in sequence(branches.get("branch_policies"))]
    require(settings.get("name") == ENVIRONMENT and settings.get("can_admins_bypass") is False
            and policy.get("custom_branch_policies") is True and policy.get("protected_branches") is False
            and number(branches.get("total_count")) == 1 and main_only == [("branch", "main")]
            and independent(rules), "environment_not_protected")


def run(args, word, env=None, timeout=60, words=None):
    """The output of one child that sees only `env`. Its errors are dropped unread. `words` names some of its exits."""
    try:
        done = subprocess.run(args, cwd=ROOT, env={"PATH": os.environ["PATH"], **(env or {})}, timeout=timeout,
                              stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                              check=False)
    except (OSError, subprocess.SubprocessError):
        raise Refused(word) from None
    require(done.returncode == 0, (words or {}).get(done.returncode, word))
    return done.stdout


def staging_database(url):
    """One login to the pinned staging database as libpq settings and as a URL, and its branch.

    Both programs get a login from the parts read here and never from the secret itself. A query can name another
    login, host, database or option, and the two programs would not read it alike, so only sslmode may be there.
    """
    try:
        parts = urlsplit(url)
        user, password, port = unquote(parts.username or ""), unquote(parts.password or ""), parts.port or 5432
    except ValueError:
        raise Refused("malformed_input") from None
    require(parts.scheme in ("postgres", "postgresql") and user and password
            and parts.query == "sslmode=verify-full" and not parts.fragment, "malformed_input")
    host, database, branch = parts.hostname or "", unquote(parts.path[1:]), user.rpartition(".")[2] if "." in user else ""
    require(STAGING_TARGET, "target_not_pinned")
    require(target_of(host, port, database, branch) == STAGING_TARGET, "wrong_target")
    login, secret, name = (quote(part, safe="") for part in (user, password, database))
    return ({"PGHOST": host, "PGPORT": str(port), "PGDATABASE": database, "PGUSER": user, "PGPASSWORD": password, "PGSSLMODE": "verify-full"},
            f"postgresql://{login}:{secret}@{host}:{port}/{name}?sslmode=verify-full", branch)


def moment(raw):
    """One UTC time exactly as the command's SQL writes it. Parsing alone also takes unpadded fields."""
    value = datetime.strptime(raw, "%Y-%m-%dT%H:%M:%SZ")
    if f"{value:%Y-%m-%dT%H:%M:%SZ}" != raw:
        raise ValueError
    return value.replace(tzinfo=timezone.utc)


def judge(raw, sha, started, finished):
    """Only a whole, current and consistent report that says clear returns."""
    try:
        report = decode_json(raw.decode())
        findings, reasons, access = report["findings"], report["reasons"], report["queue_access"]
        as_of = moment(report["as_of"])
        since = [moment(access[name]) for name in ("runtime_group_since", "migration_started_at") if access[name] is not None]
        whole = (
            len(raw) <= MAX_BYTES and set(report) == REPORT and report["report"] == "absent-servers"
            and all(type(names) is list and all(type(name) is str for name in names) for names in (findings, reasons))
            and report["state"] == ("open" if findings else "unverified" if reasons else "clear")
            and report["kept_after_purge"] in ("present", "none", "unknown")
            and set(access) == QUEUE_ACCESS and type(access["runtime_group_now"]) is bool
            and (access["runtime_group_now"] or report["state"] != "clear")
            and all(at <= as_of + SKEW for at in since)
        )
    except (KeyError, TypeError, ValueError, RecursionError):
        raise Refused("malformed_report") from None
    require(whole, "malformed_report")
    require(report["target"] == "staging", "wrong_target")
    require(report["source_sha"] == sha, "stale_revision")
    require(started - SKEW <= as_of <= finished + SKEW, "stale_reading")
    require(report["state"] == "clear", report["state"])


def check(env):
    stored, lane, token, declared = (env.get(f"STAGING_ABSENCE_{name}", "") for name in ("DATABASE_URL", "LANE_DATABASE_URL", "DISCORD_TOKEN", "SERVERS"))
    sha = env.get("GITHUB_SHA", "")
    require(stored and lane and token and declared and sha, "missing_input")
    require(all(map(SNOWFLAKE.fullmatch, declared.split(","))) and token.isascii() and token.isprintable(), "malformed_input")
    database, url, branch = staging_database(stored)
    _, lane_url, _ = staging_database(lane)
    application = tomllib.loads((ROOT / "wrangler/wrangler.toml").read_text())["env"]["staging"]["vars"]["DISCORD_APPLICATION_ID"]

    # A re-run can skip the guard job. A new dispatch cannot.
    require(env.get("GITHUB_RUN_ATTEMPT") == "1", "dispatch_again")
    main = run(["git", "ls-remote", f"https://github.com/{REPO}.git", "refs/heads/main"], "revision_unavailable")
    require(main == f"{sha}\trefs/heads/main\n".encode(), "stale_revision")
    read_only = run(["psql", "-X", "-q", "-At", "-v", "ON_ERROR_STOP=1", "-f", "sql/verify_read_only_login.sql"],
                    "login_unavailable", {"PGSSLROOTCERT": "system", "PGCONNECT_TIMEOUT": "10", **READ_ONLY, **database})
    require(read_only == b"t\n", "login_not_read_only")

    started = datetime.now(timezone.utc)
    raw = run(["target/debug/staging-migrate", "--target", "staging", "--absent-servers", "--source-sha", sha,
               "--application-id", application, "--staging-host", database["PGHOST"],
               "--staging-database", database["PGDATABASE"], "--staging-branch-id", branch,
               "--recovery-evidence-ref", ENVIRONMENT, "--acl-plan-ref", ENVIRONMENT],
              "read_failed", {"TWO_BOT_STAGING_PLAN_DATABASE_URL": url, "TWO_DATABASE_URL": lane_url, "DISCORD_TOKEN": token,
                              "STAGING_ABSENCE_SERVERS": declared, **READ_ONLY}, timeout=600, words={3: "not_synthetic"})
    judge(raw, sha, started, datetime.now(timezone.utc))


def main(argv, env):
    try:
        require(argv in (["guard"], ["check"]), "invalid_operation")
        guard(env) if argv == ["guard"] else check(env)
    except (Refused, GateError) as refusal:
        word = str(refusal)
    except Exception:
        word = "internal_error"
    else:
        print("staging absence check: " + ("admitted" if argv == ["guard"] else FOUND_NONE))
        return 0
    print(f"staging absence check: refused ({word})")
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
