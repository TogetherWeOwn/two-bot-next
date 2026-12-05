#!/usr/bin/env python3
"""Report deployed check.yml tree reuse as JSON using read-only GitHub Actions GETs.

Run with authenticated gh, optionally passing --until 2026-12-04T18:50:00Z
and --limit 30. GitHub retains logs for a limited time. Missing logs stay
unknown. Each push contributes its latest attempt. Timing includes queueing
for ci-ok wall time and excludes it for runner time. List value uses the
plan's $0.006/min and 4.349 weeks/month; public standard runners cost $0.
Wall time is reported for first attempts, where the creation time is known.
"""

import argparse
from collections import Counter
from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import re
from statistics import median
import subprocess
import sys
from time import sleep
from urllib.parse import urlencode

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json
sys.path.pop(0)


REPO = "TogetherWeOwn/two-bot-next"
RATE = 0.006
WEEKS_PER_MONTH = 4.349
PLAN_WEEKLY_PUSHES = 460
ADVISORY = {"container smoke", "ci-evidence"}
LOG_PREFIX = r"^\d{4}-\d\d-\d\dT[\d:.]+Z "
REFUSALS = {
    "tree differs:": "tree-mismatch",
    "PR head lacks main's previous tip": "base-not-ancestor",
    "main commit's parent is not": "push-parent-mismatch",
    "main commit has ": "not-squash",
    "expected one PR merged": "no-unique-merged-pr",
    "merged PR head is not in this repo": "fork",
    "no check.yml pull_request run": "source-run-missing",
    "no workflow_runs in the response": "source-run-missing",
    "newest source run ": "source-run-not-complete-or-eligible",
    "source run lacks ": "source-jobs-missing",
    "source run does not list coverage shards": "source-shards-missing",
    "source run has no full-suite marker": "source-marker-missing",
    "source run changed during": "source-run-changed",
    "lookup error fails closed:": "lookup-error",
    "no GH_TOKEN for the lookup": "lookup-token-missing",
}


def api(path, cache, *, log=False):
    command = ["gh", "api", "--method", "GET", "--cache", cache, f"repos/{REPO}/{path}"]
    if log:
        command.append("--allow-escape-sequences")
    for delay in (1, 3, 0):
        result = subprocess.run(command, capture_output=True, text=True, timeout=60, check=False)
        if not result.returncode:
            return result.stdout if log else decode_json(result.stdout, max_depth=32)
        status = re.search(r"\(HTTP (\d{3})\)", result.stderr)
        code = status[1] if status else None
        if log and code in {"404", "410"}:
            return ""
        if code not in {"502", "503", "504"} or not delay:
            suffix = f" (HTTP {code})" if code else ""
            raise ValueError(f"GitHub GET failed for {path}{suffix}")
        sleep(delay)


def workflow_runs(event, until, limit, **filters):
    query = urlencode(dict(branch="main", event=event, per_page=limit,
                           created=f"<={until}", **filters))
    return api(f"actions/workflows/check.yml/runs?{query}", "2m")


def stamp(value):
    return datetime.fromisoformat(value.replace("Z", "+00:00"))


def utc(value):
    return value.isoformat(timespec="seconds").replace("+00:00", "Z")


def log_line(log, pattern):
    return re.search(LOG_PREFIX + pattern + r"\r?$", log, re.MULTILINE)


def refusal(reason):
    if "is carried over from an earlier attempt (partial re-run)" in reason:
        return "source-partial-rerun"
    if reason.startswith("`") and " in the source run" in reason:
        return "source-job-not-green"
    return next((label for prefix, label in REFUSALS.items() if reason.startswith(prefix)),
                "other-refusal")


def job_log(job):
    if not job or job["conclusion"] in {"skipped", None}:
        return ""
    return api(f"actions/jobs/{job['id']}/logs", "24h", log=True)


def runner_seconds(job):
    start, end = job["started_at"], job["completed_at"]
    if job["conclusion"] == "skipped" or not (start and end):
        return 0
    return max(0, (stamp(end) - stamp(start)).total_seconds())


def inspect_run(run):
    run_id, attempt, event = run["id"], run["run_attempt"], run["event"]
    page = api(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100", "24h")
    jobs = {job["name"]: job for job in page["jobs"]}
    if page["total_count"] != len(jobs):
        raise ValueError(f"Incomplete or duplicate jobs in run {run_id} attempt {attempt}")

    inputs, verdict = jobs.get("job inputs changed"), jobs.get("ci-ok")
    lookup = job_log(inputs)
    mode = log_line(lookup, rf"mode: reuse=(true|false) full-suite=(true|false) .* \(event={event} draft=[^\r\n]*\)")
    refused = log_line(lookup, r"tree-reuse reuse=false")
    reason = log_line(lookup, r"tree-reuse reason=([^\r\n]*)")
    verdict_passed = verdict and verdict["conclusion"] == "success" and verdict["completed_at"]
    wall_ms = None
    if verdict_passed and attempt == 1:
        wall_ms = int((stamp(verdict["completed_at"]) - stamp(run["created_at"])).total_seconds() * 1000)

    outcome, source = "unknown", None
    if mode and mode.groups() == ("true", "false") and verdict_passed:
        attestation = job_log(verdict)
        if log_line(attestation, rf"ci-ok attested by tree identity for {run['head_sha']}:"):
            source_id = log_line(attestation, r"- source-run-id: (\d+)")
            source_attempt = log_line(attestation, r"- source-run-attempt: (\d+)")
            if source_id and source_attempt:
                outcome = "attested-hit"
                source = {"run_id": int(source_id[1]), "attempt": int(source_attempt[1])}
    elif mode and mode.groups() == ("false", "true"):
        outcome = "full-fallback" if event == "push" else "full-schedule"

    passed = {name for name, job in jobs.items() if job["conclusion"] == "success"}
    shards = {name for name in jobs if name.startswith("coverage shard (")}
    full_pass = bool(outcome.startswith("full-") and shards and shards <= passed
                     and {"check", "coverage plan", "patch coverage", "ci-ok"} <= passed)
    return {
        "run_id": run_id, "attempt": attempt, "head_sha": run["head_sha"],
        "created_at": run["created_at"], "outcome": outcome,
        "refusal": refusal(reason[1]) if refused and reason else None,
        "ci_ok_wall_ms": wall_ms, "full_suite_passed": full_pass,
        "scheduled_extras_passed": "rust tests" in passed and bool(
            {"rust nextest", "rust nextest / rust nextest"} & passed) if event == "schedule" else None,
        "coverage_shards_passed": len(shards & passed),
        "runner_seconds": sum(runner_seconds(job) for name, job in jobs.items() if name not in ADVISORY),
        "inputs_job_id": inputs["id"] if inputs else None,
        "ci_ok_job_id": verdict["id"] if verdict else None,
        "source": source,
    }


def summarize(pushes, pushes_per_week):
    hits = [row for row in pushes if row["outcome"] == "attested-hit"]
    # Full first attempts give a common main-push control. Re-runs can carry
    # jobs over or have a clock starting on a different attempt.
    full = [row["runner_seconds"] for row in pushes
            if row["full_suite_passed"] and row["attempt"] == 1]
    baseline = median(full) if full else None
    for row in pushes:
        row["estimated_avoided_runner_seconds"] = (
            baseline - row["runner_seconds"] if baseline is not None
            and row["outcome"] == "attested-hit" and row["attempt"] == 1 else None)
    estimates = [row["estimated_avoided_runner_seconds"] for row in hits
                 if row["estimated_avoided_runner_seconds"] is not None]
    avoided = sum(estimates) if estimates else (0 if not hits else None)
    hit_walls = [row["ci_ok_wall_ms"] for row in hits if row["ci_ok_wall_ms"] is not None]
    push_walls = [row["ci_ok_wall_ms"] for row in pushes if row["ci_ok_wall_ms"] is not None]
    list_value = None if avoided is None else avoided / 60 * RATE
    all_estimated = len(estimates) == len(hits) and all(row["outcome"] != "unknown" for row in pushes)
    return {
        "pushes": len(pushes), "outcomes": dict(Counter(row["outcome"] for row in pushes)),
        "refusals": dict(Counter(row["refusal"] or "no-refusal-record" for row in pushes
                                 if row["outcome"] == "full-fallback" or row["refusal"])),
        "hit_ci_ok_p50_ms": median(hit_walls) if hit_walls else None,
        "hit_timing_samples": len(hit_walls),
        "push_ci_ok_p50_ms": median(push_walls) if push_walls else None,
        "push_timing_samples": len(push_walls), "full_control_runs": len(full),
        "full_control_p50_runner_seconds": baseline, "hits_with_runner_estimate": len(estimates),
        "estimated_avoided_runner_seconds": avoided, "estimated_sample_list_usd": list_value,
        "main_pushes_last_7_days": pushes_per_week,
        "estimated_monthly_list_usd": {
            name: list_value / len(pushes) * count * WEEKS_PER_MONTH
            if all_estimated and list_value is not None and pushes else None
            for name, count in (("observed_push_rate", pushes_per_week),
                                ("plan_push_rate", PLAN_WEEKLY_PUSHES))
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--until", default=utc(datetime.now(timezone.utc)), help="UTC run creation cutoff")
    parser.add_argument("--limit", type=int, default=30, help="completed main pushes to read (1–100)")
    args = parser.parse_args()
    if not 1 <= args.limit <= 100:
        parser.error("--limit must be between 1 and 100")
    if not re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ", args.until):
        parser.error("--until must be a UTC timestamp such as 2026-12-04T18:50:00Z")
    try:
        cutoff = stamp(args.until).astimezone(timezone.utc)
    except ValueError:
        parser.error("--until must be a valid UTC date and time")
    try:
        listing = workflow_runs("push", args.until, args.limit, status="completed")["workflow_runs"]
        if len(listing) != args.limit:
            raise ValueError(f"Only {len(listing)} completed pushes available; requested {args.limit}")
        pushes = [inspect_run(run) for run in listing]
        scheduled = workflow_runs("schedule", args.until, 1, status="completed")["workflow_runs"]
        start = utc(cutoff - timedelta(days=7))
        query = urlencode(dict(branch="main", event="push", per_page=1, created=f"{start}..{args.until}"))
        volume = api(f"actions/workflows/check.yml/runs?{query}", "2m")["total_count"]
        print(json.dumps({"repository": REPO, "created_through": args.until,
                          "summary": summarize(pushes, volume), "pushes": pushes,
                          "latest_completed_schedule": inspect_run(scheduled[0]) if scheduled else None}, indent=2))
    except (ValueError, KeyError, TypeError, OSError, RecursionError, subprocess.TimeoutExpired) as exc:
        print(f"Tree reuse report failed: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
