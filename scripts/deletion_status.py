#!/usr/bin/env python3
"""Read the pending deletion counts of one database, privately.

Dispatches deletion-status.yml on main with a one-use key, opens the sealed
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
import zipfile

from rollback_proof import REPO, ProofError, gh, moment, read, require, run_identity
from script_intake import decode_json

WORKFLOW = ".github/workflows/deletion-status.yml"
NAME = "deletion-status"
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


def wait(run_id, sleep, clock):
    deadline = clock() + MAX_WAIT
    while True:
        sleep(POLL)
        run = read(f"repos/{REPO}/actions/runs/{run_id}", sleep=sleep)
        run_identity(run, WORKFLOW, "workflow_dispatch")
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


def check(raw, target, source_sha, now):
    try:
        report = decode_json(raw)
        queues = [report[key] for key in ("member_deletions", "guild_purges")]
        choices = report["level_role_choices"]
        state, rows = choices["state"], choices["rows"]
        valid = (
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
        raise ProofError("report_invalid") from None
    require(valid, "report_invalid")
    require(report["target"] == target, "report_wrong_target")
    require(report["source_sha"] == source_sha, "report_wrong_source")
    age = now - moment(report["as_of"])
    require(age >= -MAX_SKEW, "report_from_the_future")
    if age > MAX_AGE:
        raise Stale("read_again")
    return report


def take(target, *, sleep=time.sleep, clock=time.monotonic):
    with tempfile.TemporaryDirectory(prefix="deletion-status-") as directory:
        key, recipient, sealed = (Path(directory, name) for name in ("key.pem", "cert.pem", "sealed"))
        openssl("req", "-x509", "-newkey", "rsa:3072", "-noenc", "-days", "2", "-subj", f"/CN={NAME}",
                "-keyout", str(key), "-out", str(recipient))
        response = gh(f"repos/{REPO}/actions/workflows/{Path(WORKFLOW).name}/dispatches", body={
            "ref": "main",
            "inputs": {"target": target, "recipient": base64.b64encode(recipient.read_bytes()).decode()},
        })
        run_id = response.get("workflow_run_id")
        require(type(run_id) is int and run_id > 0, "dispatch_missing_run_id")
        print(f"waiting for https://github.com/{REPO}/actions/runs/{run_id}", file=sys.stderr, flush=True)
        source_sha = wait(run_id, sleep, clock)
        sealed.write_bytes(sealed_bytes(run_id, sleep))
        raw = openssl("cms", "-decrypt", "-binary", "-inform", "DER", "-in", str(sealed),
                      "-recip", str(recipient), "-inkey", str(key))
    return check(raw, target, source_sha, datetime.now(timezone.utc))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("target", choices=("staging", "production"))
    target = parser.parse_args(argv).target
    try:
        report = take(target)
    except ProofError as error:
        state = "stale" if isinstance(error, Stale) else "unavailable"
        print(json.dumps({"report": NAME, "target": target, "state": state, "reason": str(error)}))
        return 1
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
