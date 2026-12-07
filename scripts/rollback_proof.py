#!/usr/bin/env python3
"""Run the on-demand staging-only rollback proof, or use the legacy scheduled watcher.

`run --dry-run` prints the fixed dispatch contract without any network calls.
`run` dispatches deploy-staging on main exactly once, using GitHub REST
2026-03-10's returned workflow_run_id (never a search for the latest run).
The child MUST fail its error-rate gate and successfully restore both snapshot
members. A green child is a failure of the drill. `watch` is read-only except
for its `incident` GitHub issue: a finding opens (or comments on) the one
`staging-rollback-proof` issue, and a passing watch closes it.
"""

import argparse
from datetime import datetime, timedelta, timezone
import importlib
import io
import json
import os
from pathlib import Path
import re
import selectors
import subprocess
import sys
import time
import zipfile

from script_intake import decode_legacy_json, unique_object as _unique_json_object

REPO = "TogetherWeOwn/two-bot-next"
WORKFLOW = ".github/workflows/deploy-staging.yml"
PROOF_WORKFLOW = ".github/workflows/staging-rollback-drill.yml"
ARTIFACT = "staging-rollback-proof"
MAX_BYTES = 2 << 20
GH_TIMEOUT = 45
REHEARSAL_TITLE = "staging rollback proof"
MAX_WAIT = 70 * 60
MAX_AGE = timedelta(hours=30)
SHA = re.compile(r"[0-9a-f]{40}")
VERSION = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
ROLLOUT_ID = re.compile(r"[A-Za-z0-9_-]{1,128}")  # staging_rollout.identifier
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
# Actions exposes step names, not YAML step ids. Keep these names pinned.
REQUIRED_STEPS = {
    "Snapshot the pre-deploy rollback state": "success",
    "Deploy to staging": "success",
    "Verify exact new rollout and serving Worker/container readiness": "success",
    "Gate promotion on REST 5xx error rate": "failure",
    "Auto-roll back Worker version and container image": "success",
    "Upload the rollout evidence": "success",
}


class ProofError(Exception):
    """Fixed-vocabulary error, never a remote response or subprocess stderr."""


class ChildRunReadUnavailable(ProofError):
    """The first exact child lookup received a retryable HTTP status."""


# A read-only GET that hit a GitHub 5xx or a transport fault can be repeated;
# a POST dispatch never is. Only the numeric status is ever classified.
TRANSIENT_STATUS = frozenset((b"500", b"502", b"503", b"504"))
TRANSIENT_CODES = frozenset(("github_transport_failure", "github_request_transient_failure"))
READ_RETRY_DELAYS = (5, 10)


def require(condition, code):
    if not condition:
        raise ProofError(code)


def unique_object(pairs):
    return _unique_json_object(pairs, error=ProofError, message="duplicate_json_key")


def gh(path, *, body=None, binary=False, first_child_read=False, classify=False):
    args = ["gh", "api", "--method", "POST" if body is not None else "GET",
            "-H", "X-GitHub-Api-Version: 2026-03-10", path]
    if first_child_read:
        require(body is None and not binary, "child_run_read_must_be_json_get")
        args.insert(4, "--include")
    if body is not None:
        args += ["--input", "-"]
    payload = json.dumps(body).encode() if body is not None else b""
    # Dispatch bodies are tiny; never block writing a pipe-full of stdin before
    # starting the readers. Drain BOTH output pipes, bounding bytes as received.
    require(len(payload) <= 4096, "github_request_too_large")
    output = bytearray()
    errors = bytearray()
    try:
        with subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE) as child:
            try:
                deadline = time.monotonic() + GH_TIMEOUT
                child.stdin.write(payload)
                child.stdin.close()
                with selectors.DefaultSelector() as selector:
                    selector.register(child.stdout, selectors.EVENT_READ, "stdout")
                    selector.register(child.stderr, selectors.EVENT_READ, "stderr")
                    sizes = {"stdout": 0, "stderr": 0}
                    while selector.get_map():
                        remaining = deadline - time.monotonic()
                        require(remaining > 0, "github_transport_failure")
                        for key, _ in selector.select(remaining):
                            stream = key.data
                            chunk = os.read(key.fd, min(65536, MAX_BYTES - sizes[stream] + 1))
                            if not chunk:
                                selector.unregister(key.fileobj)
                                continue
                            sizes[stream] += len(chunk)
                            require(sizes[stream] <= MAX_BYTES, "github_response_too_large")
                            if stream == "stdout":
                                output.extend(chunk)
                            else:
                                errors.extend(chunk)
                                del errors[:-4096]  # keep the tail: gh ends with the status
                child.wait(timeout=max(0.001, deadline - time.monotonic()))
            finally:
                if child.poll() is None:
                    child.kill()
                child.wait()
    except (OSError, subprocess.TimeoutExpired):
        raise ProofError("github_transport_failure") from None
    if first_child_read:
        # gh --include writes the HTTP status and headers ahead of its JSON.
        # Only classify the status line, never remote JSON or stderr.
        headers, separator, output = output.partition(b"\r\n\r\n")
        status_line = headers.partition(b"\n")[0].removesuffix(b"\r")
        status = re.fullmatch(rb"HTTP/[0-9.]+ ([1-5][0-9]{2})(?: .*)?", status_line)
        code = status[1] if separator and status else None
        if child.returncode and code in (b"404", b"500", b"502", b"503", b"504"):
            raise ChildRunReadUnavailable("child_run_read_unavailable")
        if child.returncode == 0:
            require(code == b"200", "child_run_read_invalid_http_status")
    if child.returncode and classify:
        # gh ends a failed request with "gh: <message> (HTTP nnn)" or, for a
        # body without a message, "gh: HTTP nnn". Classify only the final
        # line's three-digit status, never its text. No status at all means
        # gh never got a response (connection refused, reset, DNS).
        lines = bytes(errors).strip().splitlines()
        status = re.search(rb"HTTP ([1-5][0-9]{2})\)?$", lines[-1].strip()) if lines else None
        if status is None or status[1] in TRANSIENT_STATUS:
            raise ProofError("github_request_transient_failure")
    require(child.returncode == 0, "github_request_failed_no_retry")
    if binary:
        return bytes(output)
    try:
        return decode_legacy_json(output, object_pairs_hook=unique_object)
    except (ValueError, RecursionError):
        raise ProofError("github_invalid_json") from None


def read(path, *, binary=False, sleep=None):
    """GET `path`, repeating a transient GitHub 5xx or transport fault twice.

    The proof makes dozens of reads over up to 70 minutes; one 502 must not
    discard a child that restored staging. Anything else fails at once, and
    the fixed code of the last failure is the one reported."""
    sleep = time.sleep if sleep is None else sleep
    for delay in READ_RETRY_DELAYS:
        try:
            return gh(path, binary=binary, classify=True)
        except ProofError as error:
            if str(error) not in TRANSIENT_CODES:
                raise
            sleep(delay)
    return gh(path, binary=binary, classify=True)


def moment(raw):
    try:
        value = datetime.fromisoformat(raw.replace("Z", "+00:00"))
        require(value.tzinfo is not None, "timestamp_missing_timezone")
        return value
    except (AttributeError, TypeError, ValueError):
        raise ProofError("invalid_timestamp") from None


def run_identity(run, workflow, event):
    require(isinstance(run, dict), "invalid_run")
    require(run.get("path", "").split("@")[0] == workflow
            and run.get("event") == event and run.get("head_branch") == "main"
            and (run.get("repository") or {}).get("full_name") == REPO
            and (run.get("head_repository") or {}).get("full_name") == REPO
            and SHA.fullmatch(run.get("head_sha") or ""), "run_provenance_mismatch")


def artifact_files(run_id, name):
    listing = read(f"repos/{REPO}/actions/runs/{run_id}/artifacts?per_page=100")
    require(listing.get("total_count", 101) <= 100, "artifact_listing_truncated")
    matches = [row for row in listing.get("artifacts", []) if row.get("name") == name]
    require(len(matches) == 1, "artifact_missing_or_ambiguous")
    artifact = matches[0]
    require(not artifact.get("expired") and type(artifact.get("id")) is int
            and 0 < artifact.get("size_in_bytes", 0) <= MAX_BYTES, "artifact_invalid")
    archive = read(f"repos/{REPO}/actions/artifacts/{artifact['id']}/zip", binary=True)
    try:
        with zipfile.ZipFile(io.BytesIO(archive)) as bundle:
            items = bundle.infolist()
            require(len(items) <= 30 and sum(item.file_size for item in items) <= MAX_BYTES,
                    "artifact_expansion_limit")
            # Never extract paths. Only unique basenames of bounded JSON files
            # are decoded, and no raw artifact data is printed or re-uploaded.
            files = {}
            for item in items:
                name = Path(item.filename).name
                if name.endswith((".json", ".jsonl")):
                    require(name not in files, "artifact_duplicate_filename")
                    content = bundle.read(item)
                    if name.endswith(".jsonl"):
                        files[name] = [decode_legacy_json(line, object_pairs_hook=unique_object)
                                       for line in content.splitlines() if line.strip()]
                    else:
                        files[name] = decode_legacy_json(content, object_pairs_hook=unique_object)
            return files
    except (ValueError, OSError, zipfile.BadZipFile, RuntimeError, RecursionError):
        raise ProofError("artifact_invalid_archive") from None


def validate_evidence(files):
    snapshot = files.get("staging-rollback-snapshot.json") or {}
    restore = files.get("auto-rollback-evidence.json") or {}
    error_gate = files.get("error-rate-gate.json") or {}
    require(snapshot.get("worker") == "two-bot-next-staging" and snapshot.get("has_previous") is True,
            "staging_snapshot_missing")
    require(restore.get("variant") == "staging" and restore.get("worker") == "two-bot-next-staging",
            "restore_not_staging")
    version = snapshot.get("serving_version")
    image = snapshot.get("serving_image") or ""
    digest = image.rsplit("@", 1)[-1]
    require(isinstance(version, str) and VERSION.fullmatch(version) and DIGEST.fullmatch(digest),
            "invalid_snapshot_members")
    require(restore.get("restored_version") == version
            and restore.get("restored_image_digest") == digest, "restored_snapshot_mismatch")
    prior_rollout = snapshot.get("serving_rollout_id")
    forward = files.get("evidence.json")
    forward_rollout = forward.get("rollout_id") if isinstance(forward, dict) else None
    restored_rollout = restore.get("restored_rollout_id")
    require(all(isinstance(value, str) and ROLLOUT_ID.fullmatch(value)
                for value in (prior_rollout, forward_rollout, restored_rollout))
            and restored_rollout not in (prior_rollout, forward_rollout), "restored_rollout_unproved")
    require(restore.get("takeover") is True and restore.get("gate") == "stable-200-gateway-ready"
            and not restore.get("failure"), "restore_not_stable")
    require(error_gate.get("mode") == "rehearsal" and error_gate.get("verdict") == "fail"
            and error_gate.get("firing") == ["rest_5xx_rate"], "error_gate_not_injected")
    return {"restored_version": version, "restored_image_digest": digest,
            "restored_rollout_id": restored_rollout, "gate": restore["gate"], "takeover": True}


def validate_deployed_sha(files, requested_sha):
    require(isinstance(requested_sha, str) and SHA.fullmatch(requested_sha), "requested_sha_invalid")
    evidence = files.get("evidence.json") if isinstance(files, dict) else None
    require(isinstance(evidence, dict) and evidence.get("revision") == requested_sha,
            "deployed_sha_mismatch")


def validate_shutdown(files, stop_files, run_id, requested_sha):
    require(type(run_id) is int and run_id > 0, "shutdown_run_id_invalid")
    start = files.get("staging-use.jsonl") if isinstance(files, dict) else None
    stop = stop_files.get("staging-use-release.jsonl") if isinstance(stop_files, dict) else None
    require(isinstance(start, list) and isinstance(stop, list)
            and all(isinstance(row, dict) for rows in (start, stop) for row in rows),
            "shutdown_receipt_invalid")
    validate_deployed_sha(files, requested_sha)
    windows = [row for row in start if row.get("action") == "window"]
    require(len(windows) == 1 and [row.get("action") for row in stop] == ["attempt", "status", "release"]
            and stop[0].get("operation") == "finish"
            and not any(row.get("action") in ("failed", "not-owned") for row in start),
            "shutdown_not_confirmed")
    window = windows[0]
    finish, status, release = stop
    expiry = window.get("expiresAt")
    expected_run = str(run_id)

    def same_attempt(row):
        return (isinstance(row, dict) and row.get("environment") == "staging"
                and row.get("runId") == expected_run
                and type(row.get("runAttempt")) is int and row["runAttempt"] == 1)

    def same_window(use):
        return same_attempt(use) and type(use.get("expiresAt")) is int and use["expiresAt"] == expiry

    # Rollback may rebind the initial window. Finish pins release to the
    # preceding status's build while preserving the original attempt and expiry.
    finish_sha, finish_deployment = status.get("sha"), status.get("deploymentId")
    prior, use = status.get("use"), release.get("use")
    require(all(same_attempt(row) for row in (window, finish, status, release))
            and window.get("schema") == finish.get("schema") == "two-bot-staging-pipeline.v1"
            and status.get("schema") == release.get("schema") == "two-bot-staging-use.v1"
            and window.get("sha") == requested_sha and type(expiry) is int and 0 < expiry <= 2**53 - 1
            and isinstance(finish_sha, str) and SHA.fullmatch(finish_sha) and release.get("sha") == finish_sha
            and isinstance(finish_deployment, str) and re.fullmatch(r"[a-zA-Z0-9_-]{1,128}", finish_deployment)
            and release.get("deploymentId") == finish_deployment
            and type(status.get("running")) is bool and release.get("running") is False
            and same_window(prior) and prior.get("phase") in ("preparing", "active", "released")
            and same_window(use) and use.get("phase") == "released",
            "shutdown_receipt_mismatch")


def proof_dispatch(sha):
    return {"ref": "main", "inputs": {"inject_error_rate_spike": True, "recover_prior_sha": True, "sha": sha}}


def first_child_run(path, sleep):
    # The dispatch can return the ID before GitHub exposes that run to GET.
    for delay in (5, 10):
        try:
            return gh(path, first_child_read=True)
        except ChildRunReadUnavailable:
            sleep(delay)
    return gh(path, first_child_read=True)


def prove(*, requested_sha, on_dispatch=None, sleep=None, clock=time.monotonic):
    require(isinstance(requested_sha, str) and SHA.fullmatch(requested_sha), "requested_sha_invalid")
    sleep = time.sleep if sleep is None else sleep
    dispatch = proof_dispatch(requested_sha)
    response = gh(f"repos/{REPO}/actions/workflows/deploy-staging.yml/dispatches", body=dispatch)
    run_id = response.get("workflow_run_id")
    require(type(run_id) is int and run_id > 0, "dispatch_missing_exact_run_id_no_retry")
    if on_dispatch is not None:
        on_dispatch(run_id)
    print(json.dumps({"child_run_id": run_id, "next_action": "wait_for_exact_staging_run"}), flush=True)
    deadline = clock() + MAX_WAIT
    path = f"repos/{REPO}/actions/runs/{run_id}"
    run = first_child_run(path, sleep)
    while True:
        run_identity(run, WORKFLOW, "workflow_dispatch")
        require(run.get("id") == run_id and run.get("run_attempt") == 1, "run_id_or_attempt_changed")
        if run.get("status") == "completed":
            # The run-name expression resolves after creation: early polls can
            # read the workflow name while the child still becomes the
            # rehearsal. Enforce the title only at completion (fail-closed).
            require(run.get("display_title") == REHEARSAL_TITLE, "child_not_rehearsal")
            break
        require(clock() < deadline, "staging_run_timeout_inspect_child_no_redispatch")
        sleep(30)
        run = read(path, sleep=sleep)
    require(run.get("conclusion") == "failure", "child_must_remain_red")
    jobs = read(f"repos/{REPO}/actions/runs/{run_id}/attempts/1/jobs?per_page=100", sleep=sleep)
    require(jobs.get("total_count", 101) <= 100, "jobs_listing_truncated")
    deploy = [job for job in jobs.get("jobs", []) if job.get("name") == "wrangler deploy + intended rollout gate"]
    require(len(deploy) == 1, "staging_deploy_job_missing")
    steps = deploy[0].get("steps") or []
    for name, outcome in REQUIRED_STEPS.items():
        found = [step for step in steps if step.get("name") == name]
        require(len(found) == 1 and found[0].get("conclusion") == outcome, "unexpected_staging_step_outcome")
    release_jobs = [job for job in jobs.get("jobs", []) if job.get("name") == "staging-use-release"]
    require(len(release_jobs) == 1 and release_jobs[0].get("conclusion") == "success",
            "shutdown_job_not_successful")
    files = artifact_files(run_id, "staging-rollout-evidence")
    evidence = validate_evidence(files)
    stop_files = artifact_files(run_id, f"staging-use-deploy-stop-{run_id}-1")
    validate_shutdown(files, stop_files, run_id, requested_sha)
    return dict(evidence, schema_version=1, verdict="pass", child_run_id=run_id,
                child_sha=requested_sha, workflow_sha=run["head_sha"], child_run_attempt=1, child_conclusion="failure",
                environment="staging", completed_at=moment(run.get("updated_at")).isoformat())


def check_freshness(*, now=None):
    now = now or datetime.now(timezone.utc)
    runs = read(f"repos/{REPO}/actions/workflows/staging-rollback-drill.yml/runs"
                "?branch=main&event=schedule&per_page=1").get("workflow_runs") or []
    require(len(runs) == 1, "daily_proof_missing")
    run = runs[0]
    run_identity(run, PROOF_WORKFLOW, "schedule")
    # Grade the newest scheduled run, not the newest success: an older good
    # proof must never hide today's failed, cancelled or stuck drill.
    require(run.get("status") == "completed" and run.get("conclusion") == "success",
            "daily_proof_not_green")
    require(timedelta(0) <= now - moment(run.get("created_at")) <= MAX_AGE, "daily_proof_stale")
    evidence = artifact_files(run["id"], ARTIFACT).get("proof.json") or {}
    require(type(evidence.get("schema_version")) is int and evidence["schema_version"] == 1
            and evidence.get("verdict") == "pass" and evidence.get("environment") == "staging"
            and evidence.get("child_conclusion") == "failure"
            and type(evidence.get("child_run_id")) is int and evidence["child_run_id"] > 0,
            "daily_proof_evidence_invalid")
    return {"verdict": "pass", "proof_run_id": run["id"], "child_run_id": evidence["child_run_id"],
            "proof_completed_at": moment(run.get("updated_at")).isoformat()}


INCIDENT_KEY = "staging-rollback-proof"


def incident_client():
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    return importlib.import_module("incident_issue")


def alert(code):
    client = incident_client()
    content = (f"two-bot-next ALERT staging rollback proof: {code}. "
               "Inspect the on-demand staging drill and its child run before retrying; never drill production. "
               f"Runbook: https://github.com/{REPO}/blob/main/docs/production-deploy.md#daily-staging-proof "
               f"| logs {client.run_link()}")
    try:
        client.open_incident(os.environ, INCIDENT_KEY, "staging rollback proof failed", content)
    except client.IncidentError:
        raise ProofError("alert_delivery_failed") from None


def resolve(proof_completed_at):
    # Every failed proof (scheduled or manual) alerts on this issue, so
    # activity after the graded proof completed means a newer failure: hold
    # the issue open rather than close it on an older pass.
    quiet_since = moment(proof_completed_at)
    client = incident_client()
    try:
        client.close_incident(os.environ, INCIDENT_KEY,
                              f"Daily staging rollback proof is green again. Watch run: {client.run_link()}",
                              quiet_since=quiet_since)
    except client.IncidentError:
        raise ProofError("incident_close_failed") from None


def write_evidence(path, evidence):
    path.write_text(json.dumps(evidence, sort_keys=True, indent=2) + "\n", encoding="utf-8")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("mode", choices=("run", "watch", "alert"))
    parser.add_argument("--evidence", type=Path)
    parser.add_argument("--sha", help="full staging deployment commit SHA")
    parser.add_argument("--dry-run", action="store_true", help="print the fixed contract; no network or mutation")
    args = parser.parse_args(argv)
    if args.dry_run:
        dispatch = proof_dispatch(args.sha or "<full-commit-sha>")
        print(json.dumps({"environment": "staging", "dispatch": dispatch, "mode": args.mode}))
        return 0
    child = {}
    try:
        require(os.environ.get("GITHUB_REPOSITORY") == REPO
                and os.environ.get("GITHUB_REF") == "refs/heads/main", "repository_or_ref_refused")
        if args.mode == "alert":
            alert("daily_proof_failed")
            return 0
        if args.mode == "run":
            require(args.evidence is not None, "evidence_path_required_before_dispatch")
            require(os.environ.get("GITHUB_RUN_ATTEMPT") == "1", "wrapper_rerun_refused")
            evidence = prove(requested_sha=args.sha, on_dispatch=lambda run_id: child.update(child_run_id=run_id))
            write_evidence(args.evidence, evidence)
        else:
            try:
                evidence = check_freshness()
            except (ProofError, ValueError, TypeError, KeyError, AttributeError) as error:
                code = str(error) if isinstance(error, ProofError) else "daily_proof_unreadable"
                alert(code)
                raise ProofError(code) from None
            resolve(evidence.get("proof_completed_at"))
        print(json.dumps(evidence, sort_keys=True))
        return 0
    except (ProofError, ValueError, TypeError, KeyError, AttributeError, OSError) as error:
        code = str(error) if isinstance(error, ProofError) else "proof_or_alert_failure"
        failure = dict(child, verdict="fail", code=code, retryable=False,
                       next_action="inspect_exact_child_run_and_staging_state_before_retry")
        if args.mode == "run" and args.evidence is not None:
            failure.update(schema_version=1)
            try:
                write_evidence(args.evidence, failure)
            except OSError:
                print("Could not write the staging proof receipt.", file=sys.stderr)
        print(json.dumps(failure), file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
