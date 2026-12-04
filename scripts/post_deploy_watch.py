#!/usr/bin/env python3
"""Watch production for 30 minutes after a promotion; report a breach.

Runs in the deploy-production `post-deploy-watch` job, after the `production`
job certified the new build. The in-run gates judge a few minutes of
readiness and one REST 5xx window; this watch keeps judging the same signals
for the rest of the window and reports one verdict:

  clean       30 minutes with no breach and a post-cut scheduled_events success.
  superseded  the promoted Worker version no longer serves 100% (a newer
              deploy, an operator rollback, or an operator traffic split
              moved traffic): the watch stops without touching anything.
              Without a metrics token the error-rate gate records one `skip`
              window and stops starting new ones: the token is fixed for the
              run, so respawning a window every poll only wastes processes.
  breach      any of
                - readiness: MISS_LIMIT consecutive polls (~3 min) where
                  /health is not 200, or /readyz is not 200 with gateway
                  ready and the promoted build revision; or
                - rest_5xx: a promotion error-rate gate window
                  (wrangler/scripts/promotion-error-gate.mjs, the same
                  evaluatePromotionGate() verdict as the deploy gate) fails,
                  or two windows in a row cannot scrape; or
                - scheduled_events failed before its first confirmed success.
              The workflow then restores the pre-deploy snapshot (Worker
              version AND container image) with the reviewed rollback script.
  error       Cloudflare serving state or a fresh scheduled_events success
              could not be verified before closing the watch.

The verdict goes to GITHUB_OUTPUT (`verdict`, `reason`) and the evidence file.
Evidence carries counts, fixed reason codes and IDs only: never remote
bodies, headers or credentials. Exit 0 for clean or superseded, 1 for a
breach, 3 for a watch error.
"""

import argparse
import http.client
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
# Same E402-safe convention as the other scripts/ tools.
import staging_rollout as base
import worker_container_rollback as wcr
from build_identity import is_deploy_id_shape
from production_deploy import MAX_READYZ_BYTES, _gateway_ready

from script_intake import decode_legacy_json, no_redirect_opener, read_with_overflow

GateError = base.GateError
WORKER = wcr.WORKERS["production"]
USER_AGENT = "two-bot-next-production-rollout/1.0"
DURATION_SECONDS = 1800
POLL_SECONDS = 10
MISS_LIMIT = 18  # consecutive missed polls (~3 min), the deploy gate's stability window
VERSION_EVERY_SECONDS = 60
GATE_SAMPLE_SECONDS = 240  # seconds between a window's two scrapes
SCRAPE_SLACK_SECONDS = 45  # scrape retries and node start-up per window
MIN_FINAL_SAMPLE_SECONDS = 30  # the shortest window: the last one may end past the deadline
FINAL_GRACE_SECONDS = 120  # how long past the deadline the last window may finish
GATE_ERROR_LIMIT = 2
MAX_METRICS_BYTES = 96 * 1024  # Worker /ops/metrics cap
SHA = re.compile(r"[0-9a-f]{40}")
U64 = re.compile(rb"[0-9]{1,20}")
EVENT_METRICS = (
    b'two_bot_job_runs_total{job="scheduled_events",outcome="success"}',
    b'two_bot_job_runs_total{job="scheduled_events",outcome="failure"}',
    b'two_bot_job_last_success_timestamp_seconds{job="scheduled_events"}',
)


def fetch(url):
    """(status, body) for one GET; 0 on transport failure. Never raises."""
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT, "Cache-Control": "no-cache"})
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            return response.status, read_with_overflow(response, MAX_READYZ_BYTES)
    except urllib.error.HTTPError as error:
        try:
            return error.code, read_with_overflow(error, MAX_READYZ_BYTES)
        except OSError:
            return error.code, b""
    except (OSError, ValueError):
        return 0, b""


def ready(url, sha, fetch_fn=fetch):
    """(passed, reason code) for one /health + /readyz poll."""
    status, _ = fetch_fn(url + "/health")
    if status != 200:
        return False, "health_not_200"
    status, body = fetch_fn(url + "/readyz")
    if status != 200:
        return False, "readyz_not_200"
    if len(body) > MAX_READYZ_BYTES:
        return False, "readyz_over_cap"
    try:
        report = decode_legacy_json(body.decode("utf-8"), object_pairs_hook=wcr._reject_duplicate_keys)
    except (ValueError, UnicodeDecodeError, RecursionError):
        return False, "readyz_not_json"
    if not isinstance(report, dict) or not _gateway_ready(report):
        return False, "gateway_not_ready"
    if report.get("build_revision") != sha:
        return False, "revision_mismatch"
    return True, "ready"


def scrape(url):
    """Fetch one bounded, uncached production scrape without forwarding the bearer."""
    token = os.environ.get("METRICS_SCRAPE_TOKEN")
    if not token:
        return None
    try:
        request = urllib.request.Request(url + "/ops/metrics", headers={
            "Authorization": f"Bearer {token}", "User-Agent": USER_AGENT, "Cache-Control": "no-cache",
        })
        with no_redirect_opener().open(request, timeout=10) as response:
            if response.status == 200:
                body = read_with_overflow(response, MAX_METRICS_BYTES)
                if response.length in (None, 0) and len(body) <= MAX_METRICS_BYTES:
                    return body
    except urllib.error.HTTPError as error:
        error.close()
    except (OSError, ValueError, http.client.HTTPException):
        pass
    return None


def scheduled_events(body, deploy_id):
    """Read the fixed Rust exposition rows, bound to the exact admitted build."""
    if not body or not body.endswith(b"\n"):
        return None
    expected_build = f'two_bot_build_info{{deploy_id="{deploy_id}"}} 1'.encode()
    builds, values = [], {}
    for line in body.splitlines():
        if line.startswith(b"two_bot_build_info{"):
            builds.append(line)
        name, _, value = line.partition(b" ")
        if name in EVENT_METRICS:
            if name in values or not U64.fullmatch(value) or int(value) >= 2**64:
                return None
            values[name] = int(value)
    if builds == [expected_build] and len(values) == len(EVENT_METRICS):
        return tuple(values[name] for name in EVENT_METRICS)
    return None


class Gate:
    """One promotion error-rate gate window at a time, as a child process."""

    def __init__(self, url, sha, workdir, tooling):
        self.url, self.sha, self.workdir, self.tooling = url, sha, Path(workdir), Path(tooling)
        self.child, self.index, self.errors = None, 0, 0

    def start(self, sample_seconds=GATE_SAMPLE_SECONDS):
        self.index += 1
        self.evidence = self.workdir / f"watch-error-rate-{self.index}.json"
        self.child = subprocess.Popen(
            ["node", str(self.tooling / "wrangler/scripts/promotion-error-gate.mjs"),
             "--metrics-url", self.url, "--evidence", str(self.evidence), "--sha", self.sha,
             "--sample-interval-seconds", str(sample_seconds), "--user-agent", USER_AGENT],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def poll(self):
        """None while running; otherwise the window verdict (pass/fail/skip/insufficient_data/error)."""
        if self.child is None:
            return None
        exit_code = self.child.poll()
        if exit_code is None:
            return None
        self.child = None
        try:
            receipt = decode_legacy_json(self.evidence.read_text(), object_pairs_hook=wcr._reject_duplicate_keys)
            verdict = receipt.get("verdict")
            if receipt.get("sha") != self.sha or receipt.get("mode") not in ("live", "skip"):
                return "error"
        except (OSError, ValueError, AttributeError, RecursionError):
            return "error"
        if verdict == "fail" and exit_code == 1 and receipt["mode"] == "live":
            return verdict
        if verdict in ("pass", "insufficient_data") and exit_code == 0 and receipt["mode"] == "live":
            return verdict
        if verdict == "skip" and exit_code == 0 and receipt["mode"] == "skip":
            return verdict
        return "error"

    def stop(self):
        if self.child is not None and self.child.poll() is None:
            self.child.kill()
            self.child.wait()


def watch(*, url, sha, version, deploy_id, cut_start, client, gate, now=time.monotonic,
          sleep=time.sleep, wall_time=time.time, fetch_fn=fetch, scrape_fn=scrape,
          duration=DURATION_SECONDS):
    """The watch verdict and its evidence."""
    started = now()
    evidence = {"sha": sha, "version": version, "polls": 0, "misses": 0, "max_miss_streak": 0,
                "gate_windows": [], "verdict": "clean", "reason": "no_breach",
                "scheduled_events_deploy_id": deploy_id, "scheduled_events_cut_start": cut_start,
                "scheduled_events_success_at": None, "scheduled_events_failures": None}
    streak, last_version_check, running = 0, None, False
    error_rate_exhausted = False

    def finish(verdict, reason):
        gate.stop()
        evidence.update(verdict=verdict, reason=reason, watched_seconds=int(now() - started))
        return evidence

    def serving_changed():
        try:
            current = wcr.deployments(client, WORKER)[0]
        except GateError:
            return finish("error", "cloudflare_unreadable")
        if current != version:
            reason = "split_traffic" if current is None else "version_no_longer_serving"
            return finish("superseded", reason)
        return None

    def breach(reason):
        # Re-read immediately before reporting: a breach rolls back, so it
        # must still be the promoted version that is serving.
        return serving_changed() or finish("breach", reason)

    # The last error-rate window may start late with a shorter sample, and
    # the watch waits up to FINAL_GRACE_SECONDS past the deadline for it, so
    # the final minutes are judged too.
    while now() - started < duration or (running and now() - started < duration + FINAL_GRACE_SECONDS):
        moment = now()
        if last_version_check is None or moment - last_version_check >= VERSION_EVERY_SECONDS:
            last_version_check = moment
            if result := serving_changed():
                return result
        passed, reason = ready(url, sha, fetch_fn)
        evidence["polls"] += 1
        if passed:
            streak = 0
            if evidence["scheduled_events_success_at"] is None:
                sample = scheduled_events(scrape_fn(url), deploy_id)
                if sample is not None:
                    successes, failures, last_success = sample
                    evidence["scheduled_events_failures"] = failures
                    # Check the cumulative count first. A retry between
                    # scrapes can reset the failure streak after a failure.
                    if failures:
                        return breach("scheduled_events_failure")
                    if successes and cut_start < last_success <= wall_time():
                        evidence["scheduled_events_success_at"] = last_success
        else:
            streak += 1
            evidence["misses"] += 1
            evidence["max_miss_streak"] = max(evidence["max_miss_streak"], streak)
            if streak >= MISS_LIMIT:
                return breach(f"readiness:{reason}")
        remaining = duration - (moment - started)
        if not running and remaining > 0 and not error_rate_exhausted:
            gate.start(int(max(MIN_FINAL_SAMPLE_SECONDS,
                               min(GATE_SAMPLE_SECONDS, remaining - SCRAPE_SLACK_SECONDS))))
            running = True
        verdict = gate.poll() if running else None
        if verdict is not None:
            running = False
            evidence["gate_windows"].append(verdict)
            if verdict == "skip":
                # No token for the whole run: record the gap once instead of
                # spawning a window every poll.
                error_rate_exhausted = True
            elif verdict == "fail":
                return breach("rest_5xx")
            gate.errors = gate.errors + 1 if verdict == "error" else 0
            if gate.errors >= GATE_ERROR_LIMIT:
                return breach("rest_5xx_unreadable")
        sleep(POLL_SECONDS)
    reason = "no_breach"
    if running:
        # The final window overran its grace: it counts as an unscrapeable
        # window, so it breaches only after another unscrapeable one.
        evidence["gate_windows"].append("unfinished")
        if gate.errors + 1 >= GATE_ERROR_LIMIT:
            return breach("rest_5xx_unreadable")
        reason = "no_breach_final_window_unfinished"
    if result := serving_changed():
        return result
    if evidence["scheduled_events_success_at"] is None:
        return finish("error", "scheduled_events_unverified")
    return finish("clean", reason)


def write_github(name, text):
    path = os.environ.get(name)
    if path:
        with open(path, "a", encoding="utf-8") as handle:
            handle.write(text)


def main(argv=None, *, client_factory=wcr.RollbackClient, gate_factory=Gate, **watch_kwargs):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--worker-url", required=True)
    parser.add_argument("--sha", required=True)
    parser.add_argument("--version", required=True, help="promoted Worker version ID")
    parser.add_argument("--deploy-id", required=True, help="admitted binary's stamped deploy ID")
    parser.add_argument("--cut-start", type=int, required=True, help="takeover start in Unix seconds")
    parser.add_argument("--evidence", required=True)
    parser.add_argument("--tooling", default=str(Path(__file__).resolve().parents[1]))
    args = parser.parse_args(argv)
    url = args.worker_url.strip().rstrip("/")
    try:
        origin = urllib.parse.urlsplit(url)
        https_origin = (origin.scheme == "https" and origin.hostname and origin.username is None
                        and not (origin.path or origin.query or origin.fragment))
    except ValueError:
        https_origin = False
    if not (https_origin and SHA.fullmatch(args.sha) and wcr.VERSION_ID.fullmatch(args.version)
            and is_deploy_id_shape(args.deploy_id) and args.deploy_id.endswith("+" + args.sha[:7])
            and 0 < args.cut_start <= watch_kwargs.get("wall_time", time.time)()):
        print("::error::post-deploy watch needs the production https origin, guarded SHA, "
              "promoted Worker version, admitted deploy ID and takeover start time")
        return 3
    try:
        client = client_factory(os.environ.get("CLOUDFLARE_ACCOUNT_ID"), os.environ.get("CLOUDFLARE_API_TOKEN"))
    except GateError as error:
        evidence = {"sha": args.sha, "version": args.version, "verdict": "error", "reason": str(error)}
    else:
        gate = gate_factory(url, args.sha, Path(args.evidence).parent, args.tooling)
        evidence = watch(url=url, sha=args.sha, version=args.version, deploy_id=args.deploy_id,
                         cut_start=args.cut_start, client=client, gate=gate, **watch_kwargs)
    Path(args.evidence).write_text(json.dumps(evidence, indent=2, sort_keys=True) + "\n")
    print("post-deploy watch: " + json.dumps(evidence, sort_keys=True))
    write_github("GITHUB_OUTPUT", f"verdict={evidence['verdict']}\nreason={evidence['reason']}\n")
    write_github("GITHUB_STEP_SUMMARY",
                 f"- Post-deploy watch: `{evidence['verdict']}` ({evidence['reason']}); "
                 f"{evidence.get('polls', 0)} polls, max miss streak {evidence.get('max_miss_streak', 0)}, "
                 f"error-rate windows {', '.join(evidence.get('gate_windows', [])) or 'none'}, "
                 f"scheduled events latest confirmed success (Unix seconds) "
                 f"{evidence.get('scheduled_events_success_at') or 'unverified'}\n")
    if evidence["verdict"] == "breach":
        print(f"::error::post-deploy watch breach ({evidence['reason']}): rolling back")
        return 1
    if evidence["verdict"] == "error":
        print(f"::error::post-deploy watch could not judge ({evidence['reason']}). Check the production workflow.")
        return 3
    return 0


if __name__ == "__main__":
    sys.exit(main())
