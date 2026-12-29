#!/usr/bin/env python3
"""Read the pending deletion counts of one database, privately.

With `--report community-facts` it reads instead how many community_facts rows
the first expiry of that table would delete.

Dispatches deletion-status.yml with a one-use key, on main for staging and on
the newest production- tag for production, opens the sealed
result here and prints it. Exit 0 prints a fresh reading. Any other exit prints
`unavailable` or `stale` with no counts, which never means zero.
See docs/runbook.md, "Pending deletion counts".
"""

import argparse
import base64
from datetime import datetime, timedelta, timezone
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import tomllib
import zipfile

from rollback_proof import REPO, ProofError, gh, moment, read, require, run_identity
from script_intake import decode_json, expect_object, require_int, require_list, require_object, require_str

WORKFLOW = ".github/workflows/deletion-status.yml"
NAME = "deletion-status"
CENSUS = "community-facts"
NEWEST_TAG = """{repository(owner: "%s", name: "%s") {refs(refPrefix: "refs/tags/", query: "production-", first: 1,
  orderBy: {field: TAG_COMMIT_DATE, direction: DESC}) {nodes {name}}}}""" % tuple(REPO.split("/"))
CONFIG = Path(__file__).resolve().parents[1] / "wrangler/wrangler.toml"
CLASSES = {"message_created", "voice_session_started", "voice_session_ended", "member_joined",
           "rules_accepted", "event_attended"}
MAX_WAIT = 45 * 60
POLL = 15
MAX_AGE = timedelta(minutes=10)
MAX_SKEW = timedelta(minutes=1)
# Choice state -> whether the table was counted.
COUNTED = {"pre_migration": False, "unavailable": False, "unknown": True, "precludes_rollback": True}


class Stale(ProofError):
    pass


def openssl(*args, data=None):
    try:
        done = subprocess.run(["openssl", *args], input=data, capture_output=True, check=True, timeout=60)
    except (OSError, subprocess.SubprocessError):
        raise ProofError("openssl_failed") from None
    return done.stdout


def dispatch_ref(target: str) -> str:
    """Production's login opens only for a production- tag."""
    if target != "production":
        return "main"
    answer = gh("graphql", body={"query": NEWEST_TAG})
    try:
        data = require_object(expect_object(answer), "data")
        refs = require_object(require_object(data, "repository"), "refs")
        nodes = require_list(refs, "nodes")
        if not nodes:
            raise ProofError("no_production_tag")
        name = require_str(expect_object(nodes[0]), "name")
    except (ValueError, RecursionError):
        raise ProofError("no_production_tag") from None
    require(name.startswith("production-"), "no_production_tag")
    return name


def wait(run_id, branch, sleep, clock):
    deadline = clock() + MAX_WAIT
    while True:
        sleep(POLL)
        run = read(f"repos/{REPO}/actions/runs/{run_id}", sleep=sleep)
        run_identity(run, WORKFLOW, "workflow_dispatch", branch)
        require(run.get("id") == run_id and run.get("run_attempt") == 1, "run_provenance_mismatch")
        if run.get("status") == "completed":
            require(run.get("conclusion") == "success", "run_failed_see_its_log")
            return run["head_sha"]
        require(clock() < deadline, "run_timeout")


def sealed_bytes(run_id, sleep):
    listing = read(f"repos/{REPO}/actions/runs/{run_id}/artifacts", sleep=sleep)
    found = [row["id"] for row in listing.get("artifacts", []) if row.get("name") == NAME]
    require(len(found) == 1, "artifact_missing_or_ambiguous")
    archive = read(f"repos/{REPO}/actions/artifacts/{found[0]}/zip", binary=True, sleep=sleep)
    try:
        with zipfile.ZipFile(io.BytesIO(archive)) as bundle:
            return bundle.read(f"{NAME}.cms")
    except (KeyError, OSError, RuntimeError, zipfile.BadZipFile):
        raise ProofError("artifact_invalid_archive") from None


def count(value):
    return type(value) is int and value >= 0


def deletion_status(report):
    try:
        queues = [report[key] for key in ("member_deletions", "guild_purges")]
        choices = report["level_role_choices"]
        state, rows = choices["state"], choices["rows"]
        return (
            set(report) == {"report", "target", "source_sha", "as_of", "member_deletions",
                            "guild_purges", "level_role_choices"}
            and report["report"] == NAME
            and all(set(queue) == {"pending", "oldest_age_minutes"} and count(queue["pending"])
                    and (count(queue["oldest_age_minutes"]) if queue["pending"]
                         else queue["oldest_age_minutes"] is None) for queue in queues)
            and set(choices) == {"state", "rows"} and state in COUNTED
            and (count(rows) and (rows > 0) == (state == "precludes_rollback") if COUNTED[state]
                 else rows is None)
        )
    except (KeyError, TypeError, ValueError, RecursionError):
        return False


def community_facts(report):
    try:
        return (
            set(report) == {"report", "target", "source_sha", "as_of", "v12_effective_at",
                            "provisional", "classes"}
            and report["report"] == CENSUS and report["provisional"] == ["event_attended"]
            and set(report["classes"]) == CLASSES
            and all(set(row) == {"total", "eligible", "unreadable"} and all(map(count, row.values()))
                    and row["eligible"] + row["unreadable"] <= row["total"]
                    for row in report["classes"].values())
        )
    except (KeyError, TypeError, ValueError, AttributeError):
        return False


def v12_setting(target):
    """The date retention uses on `target`, or None where v12 is not in force."""
    try:
        return tomllib.loads(CONFIG.read_text())["env"][target]["vars"].get("V12_EFFECTIVE_AT")
    except (OSError, KeyError, ValueError):
        raise ProofError("wrangler_config_unreadable") from None


def check(raw, target, source_sha, now, name=NAME):
    try:
        report = decode_json(raw)
    except (TypeError, ValueError, RecursionError):
        raise ProofError("report_invalid") from None
    require({NAME: deletion_status, CENSUS: community_facts}[name](report), "report_invalid")
    require(report["target"] == target, "report_wrong_target")
    require(report["source_sha"] == source_sha, "report_wrong_source")
    if name == CENSUS:
        require(report["v12_effective_at"] == v12_setting(target), "report_wrong_v12_date")
    age = now - moment(report["as_of"])
    require(age >= -MAX_SKEW, "report_from_the_future")
    if age > MAX_AGE:
        raise Stale("read_again")
    return report


def take(target, name=NAME, *, sleep=time.sleep, clock=time.monotonic):
    with tempfile.TemporaryDirectory(prefix="deletion-status-") as directory:
        key, recipient, sealed = (Path(directory, name) for name in ("key.pem", "cert.pem", "sealed"))
        openssl("req", "-x509", "-newkey", "rsa:3072", "-noenc", "-days", "2", "-subj", f"/CN={NAME}",
                "-keyout", str(key), "-out", str(recipient))
        inputs = {"target": target, "recipient": base64.b64encode(recipient.read_bytes()).decode()}
        if name != NAME:
            inputs["report"] = name
        branch = dispatch_ref(target)
        response = gh(f"repos/{REPO}/actions/workflows/{Path(WORKFLOW).name}/dispatches", body={
            "ref": branch,
            "inputs": inputs,
        })
        try:
            run_id = require_int(expect_object(response), "workflow_run_id", low=1)
        except (ValueError, RecursionError):
            raise ProofError("dispatch_missing_run_id") from None
        print(f"waiting for https://github.com/{REPO}/actions/runs/{run_id}", file=sys.stderr, flush=True)
        source_sha = wait(run_id, branch, sleep, clock)
        sealed.write_bytes(sealed_bytes(run_id, sleep))
        raw = openssl("cms", "-decrypt", "-binary", "-inform", "DER", "-in", str(sealed),
                      "-recip", str(recipient), "-inkey", str(key))
    return check(raw, target, source_sha, datetime.now(timezone.utc), name)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("target", choices=("staging", "production"))
    parser.add_argument("--report", choices=(NAME, CENSUS), default=NAME)
    args = parser.parse_args(argv)
    target, name = args.target, args.report
    try:
        report = take(target, name)
    except ProofError as error:
        state = "stale" if isinstance(error, Stale) else "unavailable"
        print(json.dumps({"report": name, "target": target, "state": state, "reason": str(error)}))
        return 1
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
