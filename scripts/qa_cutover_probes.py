#!/usr/bin/env python3
"""Read-only cutover acceptance probes for the bot HTTP surface (stdlib only)."""

import argparse
import http.client
import json
import math
import os
import sys
import time
from dataclasses import dataclass
from urllib.parse import urlsplit
import urllib.error
import urllib.request

from build_identity import (
    UNSTAMPED,
    is_build_id_shape,
    is_build_revision_shape,
)

from script_intake import (
    decode_legacy_json,
    no_redirect_opener,
    read_with_overflow,
    unique_object as _unique_json_object,
)

BODY_CAP = 64 << 10
DEFAULT_TIMEOUT_SECONDS = 10
TIMEOUT_MAX_SECONDS = 60
# Cloudflare rejects the default "Python-urllib/x.y" agent at the edge with 403
# (error 1010), so an explicit agent is required for the probe to reach the Worker.
USER_AGENT = "two-bot-next-staging-rollout/1.0"
KNOWN_STATUSES = ("ready", "starting", "down")
REQUIRED_COMPONENTS = ("process", "gateway")
KNOWN_COMPONENTS = frozenset({"process", "gateway", "database", "token_invalid"})
JOB_CADENCE_SECONDS = {
    "counter": 60,
    "member_unban_sweep": 30,
    "self_role_recovery": 30,
    "automod_expiry": 60,
    "scheduled_messages": 15,
    "settings": 15,
    "rank": 600,
    "scheduled_events": 600,
    "inactivity": 3600,
    "presence_probe": 3600,
}
JOB_TIMEOUT_SECONDS = {
    "counter": 45,
    "member_unban_sweep": 180,
    "self_role_recovery": 25,
    "automod_expiry": 5,
    "scheduled_messages": 120,
    "settings": 10,
    "rank": 120,
    "scheduled_events": 120,
    "inactivity": 120,
    "presence_probe": 120,
}
WARN_LAST_SUCCESS_AGE_SECONDS = {
    name: JOB_CADENCE_SECONDS[name] + JOB_TIMEOUT_SECONDS[name]
    for name in JOB_CADENCE_SECONDS
}
MAX_LAST_SUCCESS_AGE_SECONDS = {
    name: 2 * JOB_CADENCE_SECONDS[name] + JOB_TIMEOUT_SECONDS[name]
    for name in JOB_CADENCE_SECONDS
}
MAX_DISPLAY_AGE_SECONDS = 9_999_999_999
MAX_DISPLAY_FAILURES = 999_999_999
# Only these last_error_class values may reach diagnostics; anything else is
# reported as unrecognized, never echoed. Source: JobErrorClass,
# crates/core/src/metrics.rs (serde snake_case); null means no failure yet.
JOB_ERROR_CLASSES = frozenset({
    "database", "rest", "configuration", "timeout", "panic", "feed",
    "recovery_required",
})
DEFAULT_FAIL_CODE = "check_failed"
DEFAULT_FAIL_ACTION = "inspect the failing check and re-run the probe"
CHECK_PASSED_ACTION = "no action needed"


class ProbeError(Exception):

    def __init__(self, message, code=DEFAULT_FAIL_CODE,
                 next_action=DEFAULT_FAIL_ACTION):
        super().__init__(message)
        self.code = code
        self.next_action = next_action


class DuplicateKeyError(ValueError):
    """A JSON object repeats a key; the message never carries key/value data."""


def _reject_duplicate_keys(pairs):
    return _unique_json_object(pairs, error=DuplicateKeyError)


def decode_strict(body):
    return decode_legacy_json(body, object_pairs_hook=_reject_duplicate_keys)


@dataclass(frozen=True)
class Result:
    name: str
    ok: bool
    reason: str
    source: str
    code: str = DEFAULT_FAIL_CODE
    next_action: str = DEFAULT_FAIL_ACTION

    def line(self):
        return f"{'PASS' if self.ok else 'FAIL'} {self.name}: {self.reason} [{self.source}]"

    def verdict_row(self):
        return {"id": self.name,
                "verdict": "PASS" if self.ok else "FAIL",
                "code": self.code,
                "next_action": self.next_action,
                "detail": self.reason}


SRC_SERVER = "crates/bot/src/server.rs"
SRC_HEALTH = "crates/core/src/health.rs"
SRC_GATEWAY = "crates/bot/src/gateway.rs"
SRC_JOBS = "crates/bot/src/jobs.rs"
SRC_FENCE = "wrangler/src/ownership.ts"


def valid_timeout(value):
    return math.isfinite(value) and 0 < value <= TIMEOUT_MAX_SECONDS


def normalize_base(url):
    if not url:
        raise ProbeError("no base URL given (--base-url or QA_PROBE_BASE_URL)",
                         code="origin_missing",
                         next_action="pass a bare http(s) origin as "
                                     "--base-url or QA_PROBE_BASE_URL")
    try:
        parts = urlsplit(url)
    except ValueError:
        raise ProbeError("refusing: base URL is malformed",
                         code="origin_malformed",
                         next_action="pass a bare http(s) origin such as "
                                     "https://staging.example")
    try:
        port = parts.port
    except ValueError:
        raise ProbeError("refusing: base URL has an unusable port",
                         code="origin_bad_port",
                         next_action="pass a bare http(s) origin with a usable "
                                     "port 1-65535 or no port")
    if port is not None and not 1 <= port <= 65535:
        raise ProbeError("refusing: base URL has an unusable port",
                         code="origin_bad_port",
                         next_action="pass a bare http(s) origin with a usable "
                                     "port 1-65535 or no port")
    if parts.scheme not in ("http", "https"):
        raise ProbeError("refusing: base URL is not http(s)",
                         code="origin_bad_scheme",
                         next_action="pass a bare http or https origin as --base-url")
    if parts.username or parts.password:
        raise ProbeError("refusing: base URL must not carry credentials",
                         code="origin_has_credentials",
                         next_action="remove credentials from --base-url; "
                                     "probes send no credentials")
    if parts.path not in ("", "/") or parts.query or parts.fragment:
        raise ProbeError("refusing: base URL must be a bare origin, no path",
                         code="origin_not_bare",
                         next_action="pass a bare origin without path, query "
                                     "or fragment")
    host = parts.hostname or ""
    if not host:
        raise ProbeError("refusing: base URL has no host",
                         code="origin_missing_host",
                         next_action="pass a bare http(s) origin with a nonempty host")
    try:
        host.encode("idna")
    except UnicodeError:
        # Mirrors the IDNA encoding socket.getaddrinfo applies before any
        # packet: an overlong label would otherwise escape the fetch guards
        # (UnicodeError is a ValueError, not an OSError) with a traceback.
        raise ProbeError("refusing: base URL host is not usable",
                         code="origin_bad_host",
                         next_action="pass a bare http(s) origin with a usable "
                                     "DNS host") from None
    if ":" in host and not host.startswith("["):
        host = f"[{host}]"
    port_suffix = f":{port}" if port else ""
    return f"{parts.scheme}://{host}{port_suffix}"


def fetch(url, timeout):
    opener = no_redirect_opener()
    try:
        with opener.open(urllib.request.Request(url, headers={"User-Agent": USER_AGENT},
                                               method="GET"),
                         timeout=timeout) as response:
            return response.status, read_with_overflow(response, BODY_CAP)
    except urllib.error.HTTPError as e:
        return e.code, read_with_overflow(e, BODY_CAP)


MAX_NESTING_DEPTH = 32


def exceeds_nesting_budget(value):
    pending = [(value, 1)]
    while pending:
        node, level = pending.pop()
        if isinstance(node, dict):
            children = list(node.values())
        elif isinstance(node, list):
            children = node
        else:
            continue
        if level > MAX_NESTING_DEPTH:
            return True
        pending.extend((child, level + 1) for child in children)
    return False


def decode(body):
    try:
        parsed = decode_strict(body)
    except DuplicateKeyError:
        raise
    except (ValueError, UnicodeDecodeError, RecursionError):
        return None
    if exceeds_nesting_budget(parsed):
        return None
    return parsed


def canonical_build_identity(report):
    if not isinstance(report, dict):
        return None
    revision, build_id = report.get("build_revision"), report.get("build_id")
    if revision == UNSTAMPED and build_id == UNSTAMPED:
        return revision, build_id
    if is_build_revision_shape(revision) and is_build_id_shape(build_id):
        return revision, build_id
    return None


def check_liveness(status, body):
    if status != 200:
        raise ProbeError(f"/health answered {status}, expected 200",
                         code="liveness_bad_status",
                         next_action="inspect the target /health route and "
                                     "re-run the probe")
    if len(body) > BODY_CAP:
        raise ProbeError("/health answered over the body cap",
                         code="liveness_over_body_cap",
                         next_action="inspect why /health answered over the "
                                     "64 KiB body cap")
    try:
        parsed = decode(body)
    except DuplicateKeyError:
        raise ProbeError("/health carries duplicate JSON object keys",
                         code="liveness_duplicate_keys",
                         next_action="inspect why /health carries duplicate "
                                     "JSON object keys")
    if parsed != {"status": "ok"}:
        raise ProbeError("/health 200 without {\"status\": \"ok\"}",
                         code="liveness_bad_shape",
                         next_action="inspect the target /health route and "
                                     "re-run the probe")
    return "/health 200 {\"status\": \"ok\"}: process answers HTTP"


def check_readyz_shape(status, body):
    inspect_breakdown = ("inspect the target /readyz breakdown and re-run "
                         "the probe")
    if len(body) > BODY_CAP:
        raise ProbeError("/readyz answered over the body cap",
                         code="readyz_over_body_cap",
                         next_action="inspect why /readyz answered over the "
                                     "64 KiB body cap")
    try:
        report = decode(body)
    except DuplicateKeyError:
        raise ProbeError(f"/readyz {status} carries duplicate JSON object keys",
                         code="readyz_duplicate_keys",
                         next_action="inspect why /readyz carries duplicate "
                                     "JSON object keys")
    if isinstance(report, dict) and report.get("error"):
        raise ProbeError("/readyz refused with an error field (ownership "
                         "fence or proxy refusal, not the container breakdown)",
                         code="readyz_refused_error",
                         next_action="read Worker ownership state; this is not "
                                     "the container breakdown")
    if status in (301, 302, 303, 307, 308):
        raise ProbeError(f"/readyz answered {status}: refusing to follow a redirect",
                         code="readyz_redirect",
                         next_action="probe the container origin directly; "
                                     "redirects are never followed")
    components = report.get("components") if isinstance(report, dict) else None
    if (not isinstance(components, list) or not components
            or not all(isinstance(c, list) and len(c) == 2
                       and isinstance(c[0], str) and c[0]
                       and c[1] in KNOWN_STATUSES for c in components)):
        raise ProbeError(f"/readyz {status} without the components breakdown "
                         "(expected [[name, ready|starting|down], ...])",
                         code="readyz_bad_shape",
                         next_action=inspect_breakdown)
    names = [c[0] for c in components]
    if len(set(names)) != len(names):
        raise ProbeError(f"/readyz {status} repeats a component name",
                         code="readyz_duplicate_component",
                         next_action=inspect_breakdown)
    if any(name not in KNOWN_COMPONENTS for name in names):
        raise ProbeError(f"/readyz {status} carries an unknown component name",
                         code="readyz_unknown_component",
                         next_action=inspect_breakdown)
    state = dict(components)
    missing = [name for name in REQUIRED_COMPONENTS if name not in state]
    if missing:
        raise ProbeError(f"/readyz breakdown lacks {', '.join(missing)}",
                         code="readyz_missing_component",
                         next_action=inspect_breakdown)
    for key in ("build_revision", "build_id"):
        if not isinstance(report.get(key), str):
            raise ProbeError(f"/readyz breakdown lacks {key!r} build identity",
                             code="readyz_missing_build_identity",
                             next_action="inspect why /readyz omits "
                                         "build_revision/build_id")
    if canonical_build_identity(report) is None:
        raise ProbeError("/readyz build identity is not the canonical stamped "
                         "shape or the exact unknown pair (expected 40-hex "
                         "build_revision and digits-digits build_id)",
                         code="readyz_bad_build_identity",
                         next_action="inspect why /readyz build identity is "
                                     "not canonical")
    ready = all(value == "ready" for value in state.values())
    expected = 200 if ready else 503
    if status != expected:
        raise ProbeError(f"/readyz {status} disagrees with its breakdown "
                         f"({'all ready' if ready else 'not all ready'}, expected {expected})",
                         code="readyz_status_disagrees",
                         next_action="inspect why the /readyz status disagrees "
                                     "with its breakdown")
    return state, (f"/readyz {status}: "
                   f"{', '.join(f'{k}={v}' for k, v in state.items())} "
                   f"(build {report['build_revision']:.20}/{report['build_id']:.20})")


def check_gateway(state, status, expect_ready):
    gateway = state["gateway"]
    if gateway == "ready":
        note = "gateway ready: READY dispatch committed"
        if status == 200:
            return note
        if expect_ready:
            raise ProbeError(f"{note}, but HTTP {status}: service not ready",
                             code="gateway_service_not_ready",
                             next_action="inspect the down components, then "
                                         "re-run with --expect-ready once 200")
        return f"{note}, but HTTP {status} (truthful, probe stays green)"
    if status == 503 and gateway in ("down", "starting"):
        note = f"gateway {gateway}: parked, not E2E approval"
        if expect_ready:
            raise ProbeError(f"{note}; --expect-ready needs gateway ready",
                             code="gateway_parked",
                             next_action="start the gateway prerequisites, or "
                                         "drop --expect-ready to grade "
                                         "truthfulness only")
        return f"{note} (truthful 503, probe stays green)"
    raise ProbeError(f"gateway {gateway!r} disagrees with HTTP {status}",
                     code="gateway_disagrees",
                     next_action="inspect why the gateway state disagrees "
                                 "with the HTTP status")


def _field_age_seconds(entry, field, now_ms):
    last = entry.get(field)
    if isinstance(last, bool) or not isinstance(last, (int, float)):
        return None
    if isinstance(last, float) and not math.isfinite(last):
        raise ProbeError(f"nonfinite {field} (refusing to grade freshness "
                         f"from NaN/Infinity)",
                         code="jobs_nonfinite_field",
                         next_action="inspect why the job timestamp is not "
                                     "finite and re-run the probe")
    return min(MAX_DISPLAY_AGE_SECONDS, max(0, int(now_ms - last) // 1000))


def job_age_seconds(entry, now_ms):
    return _field_age_seconds(entry, "last_success", now_ms)


def consecutive_failures(entry):
    failures = entry.get("consecutive_failures")
    if isinstance(failures, bool) or not isinstance(failures, (int, float)):
        return 0
    if isinstance(failures, float) and not math.isfinite(failures):
        raise ProbeError("nonfinite consecutive_failures (refusing to grade "
                         "freshness from NaN/Infinity)",
                         code="jobs_nonfinite_field",
                         next_action="inspect why the failure count is not "
                                     "finite and re-run the probe")
    return min(MAX_DISPLAY_FAILURES, max(0, int(failures)))


def check_jobs(report, now_ms=None, enforce_freshness=True):
    jobs = report.get("jobs")
    if not isinstance(jobs, dict) or not jobs:
        raise ProbeError("/readyz carries no informational jobs map",
                         code="jobs_missing_map",
                         next_action="inspect why /readyz omits the "
                                     "informational jobs map")
    bad = [name for name, entry in jobs.items()
           if not isinstance(entry, dict)
           or not isinstance(entry.get("parked"), bool)
           or not isinstance(entry.get("running"), bool)]
    if bad:
        raise ProbeError(f"/readyz jobs map has {len(bad)} malformed entries",
                         code="jobs_malformed_entries",
                         next_action="inspect why /readyz job entries lack "
                                     "parked/running booleans")
    if now_ms is None:
        now_ms = int(time.time() * 1000)
    parked_while_degraded = sum(1 for entry in jobs.values()
                                if entry.get("parked"))
    if not enforce_freshness:
        return (f"{len(jobs)} jobs reported while degraded: freshness not "
                f"graded ({parked_while_degraded} parked; informational, "
                f"never gates readiness)")
    stale, warns = [], []
    parked, fresh, not_yet = 0, 0, 0
    ungraded = []
    for name in sorted(jobs):
        entry = jobs[name]
        if entry.get("parked"):
            parked += 1
            continue
        limit = MAX_LAST_SUCCESS_AGE_SECONDS.get(name)
        if limit is None:
            ungraded.append(name)
            continue
        nonfinite_field = None
        for field in ("last_success", "last_start", "consecutive_failures"):
            value = entry.get(field)
            if isinstance(value, float) and not math.isfinite(value):
                nonfinite_field = field
                break
        if nonfinite_field is not None:
            stale.append(f"{name} has nonfinite {nonfinite_field} "
                         f"(unassessable freshness)")
            continue
        age = job_age_seconds(entry, now_ms)
        if age is None:
            failures = consecutive_failures(entry)
            if failures > 0:
                detail = f"{name}=no-success {failures} consecutive failures"
                error = entry.get("last_error_class")
                if isinstance(error, str) and error in JOB_ERROR_CLASSES:
                    detail += f" (last error {error})"
                elif isinstance(error, str) and error:
                    detail += " (last error class unrecognized)"
                stale.append(detail)
                continue
            started = _field_age_seconds(entry, "last_start", now_ms)
            if started is not None and started > limit:
                stale.append(f"{name}=last_start {started}s ago with no "
                             f"success (>{limit}s)")
                continue
            not_yet += 1
            continue
        if age > limit:
            stale.append(f"{name}={age}s > {limit}s")
        else:
            fresh += 1
            if age > WARN_LAST_SUCCESS_AGE_SECONDS[name]:
                warns.append(f"{name}={age}s")
    if stale:
        shown = ", ".join(stale)
        raise ProbeError(f"stale jobs past max_last_success_age_seconds or "
                         f"failing with no success: {shown}",
                         code="jobs_stale_or_failing",
                         next_action="inspect the failing jobs on the target "
                                     "and re-run the probe")
    parts = [f"{fresh} jobs fresh within cadence"]
    if ungraded:
        parts.append(f"{len(ungraded)} ungraded")
    if not_yet:
        parts.append(f"{not_yet} not yet run")
    parts.append(f"{parked} parked")
    reason = ", ".join(parts) + " (informational; never gates readiness)"
    if warns:
        reason += f" [warn: {', '.join(warns)}]"
    return reason


def run(args, fetch_fn=None):
    results = []
    shape_source = f"{SRC_SERVER}, {SRC_HEALTH}"
    no_breakdown = "fix the readiness-shape failure first"

    def record(name, source, check, *check_args, ok_code):
        try:
            results.append(Result(name, True, check(*check_args), source,
                                  ok_code, CHECK_PASSED_ACTION))
        except ProbeError as e:
            results.append(Result(name, False, str(e), source,
                                  e.code, e.next_action))

    try:
        base = normalize_base(args.base_url)
    except ProbeError as e:
        return None, [Result("base-url", False, str(e),
                             "scripts/qa_cutover_probes.py", e.code, e.next_action)]

    fetch_one = fetch_fn if fetch_fn is not None else (lambda url: fetch(url, args.timeout))
    unreachable = "check the probe target is reachable and re-run the probe"
    try:
        health_status, health_body = fetch_one(base + "/health")
    except (OSError, http.client.HTTPException, UnicodeError) as e:
        return None, [Result("liveness", False,
                             f"/health did not respond ({e.__class__.__name__})",
                             SRC_SERVER, "liveness_no_response", unreachable)]
    try:
        readyz_status, readyz_body = fetch_one(base + "/readyz")
    except (OSError, http.client.HTTPException, UnicodeError) as e:
        record("liveness", SRC_SERVER, check_liveness, health_status,
               health_body, ok_code="liveness_ok")
        results.append(Result("readiness-shape", False,
                              f"/readyz did not respond ({e.__class__.__name__})",
                              shape_source, "readyz_no_response", unreachable))
        return None, results
    record("liveness", SRC_SERVER, check_liveness, health_status, health_body,
           ok_code="liveness_ok")

    if len(readyz_body) > BODY_CAP:
        oversize = "/readyz answered over the body cap"
        oversize_action = ("inspect why /readyz answered over the 64 KiB "
                           "body cap")
        results.append(Result("readiness-shape", False, oversize, shape_source,
                              "readyz_over_body_cap", oversize_action))
        results.append(Result("gateway-state", False,
                              "no truthful breakdown to read gateway from", SRC_GATEWAY,
                              "gateway_no_breakdown", no_breakdown))
        results.append(Result("jobs-map", False,
                              "no truthful breakdown to read jobs from", SRC_JOBS,
                              "jobs_no_breakdown", no_breakdown))
        results.append(Result("fence-watch", False,
                              "no truthful breakdown to rule out a fence refusal",
                              SRC_FENCE, "fence_no_breakdown", no_breakdown))
        return None, results
    try:
        report = decode(readyz_body)
    except DuplicateKeyError:
        report = None
    try:
        state, shape_reason = check_readyz_shape(readyz_status, readyz_body)
    except ProbeError as e:
        results.append(Result("readiness-shape", False, str(e), shape_source,
                              e.code, e.next_action))
        results.append(Result("gateway-state", False,
                              "no truthful breakdown to read gateway from", SRC_GATEWAY,
                              "gateway_no_breakdown", no_breakdown))
        results.append(Result("jobs-map", False,
                              "no truthful breakdown to read jobs from", SRC_JOBS,
                              "jobs_no_breakdown", no_breakdown))
        if isinstance(report, dict) and report.get("error"):
            results.append(Result("fence-watch", False, str(e), SRC_FENCE,
                                  "fence_refusal_present",
                                  "read Worker ownership state; this is not "
                                  "the container breakdown"))
        else:
            results.append(Result("fence-watch", False,
                                  "no truthful breakdown to rule out a fence refusal",
                                  SRC_FENCE, "fence_no_breakdown", no_breakdown))
        return report, results
    results.append(Result("readiness-shape", True, shape_reason, shape_source,
                          "readiness_shape_ok", CHECK_PASSED_ACTION))
    record("gateway-state", SRC_GATEWAY, check_gateway, state,
           readyz_status, args.expect_ready, ok_code="gateway_state_ok")
    enforce = readyz_status == 200 or bool(args.expect_ready)
    record("jobs-map", SRC_JOBS,
           lambda rep: check_jobs(rep, enforce_freshness=enforce), report,
           ok_code="jobs_map_ok")
    if isinstance(report, dict) and report.get("error"):
        results.append(Result("fence-watch", False,
                              "container breakdown carries an error field",
                              SRC_FENCE, "fence_error_present",
                              "read Worker ownership state; this is not "
                              "the container breakdown"))
    else:
        results.append(Result("fence-watch", True,
                              "container breakdown, no ownership refusal", SRC_FENCE,
                              "fence_watch_ok", CHECK_PASSED_ACTION))
    return report, results


JSON_PASS_ACTION = "all cutover probes passed: proceed with the cutover gate"
JSON_FAIL_ACTION = ("one or more cutover probes failed: fix the target and "
                    "re-run the probe")


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--base-url", default=os.environ.get("QA_PROBE_BASE_URL"),
                        help="bare http(s) origin to probe (default: $QA_PROBE_BASE_URL)")
    parser.add_argument("--expect-ready", action="store_true",
                        help="fail gateway-state unless the service is ready "
                             "(default: a truthful parked 503 stays green)")
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_SECONDS,
                        help=f"seconds per GET, finite and within (0, 60] "
                             f"(default: {DEFAULT_TIMEOUT_SECONDS})")
    parser.add_argument("--evidence", default=None,
                        help="receipt path written when both routes answer")
    parser.add_argument("--json", action="store_true",
                        help="print one machine-readable JSON verdict object "
                             "instead of text lines")
    return parser.parse_args(argv)


def main(argv=None, fetch_fn=None):
    args = parse_args(argv)
    if not valid_timeout(args.timeout):
        print("qa_cutover_probes: --timeout must be a finite number of seconds "
              "greater than 0 and at most 60", file=sys.stderr)
        return 2
    report, results = run(args, fetch_fn)
    passed = report is not None and all(r.ok for r in results)
    evidence_error = None
    if passed and args.evidence:
        receipt = {"utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                   "result": "pass",
                   "expect_ready": args.expect_ready,
                   "checks": [{"check": r.name, "verdict": "pass",
                               "detail": r.reason, "source": r.source} for r in results]}
        try:
            with open(args.evidence, "w", encoding="utf-8") as handle:
                json.dump(receipt, handle, indent=2)
                handle.write("\n")
        except OSError as error:
            evidence_error = error.__class__.__name__
    if args.json:
        rows = [r.verdict_row() for r in results]
        if evidence_error is not None:
            rows.append({
                "id": "evidence",
                "verdict": "FAIL",
                "code": "evidence_not_written",
                "next_action": ("check the --evidence path is writable "
                                "and re-run the probe"),
                "detail": (f"evidence receipt not written "
                           f"({evidence_error})"),
            })
        verdict = "PASS" if passed and evidence_error is None else "FAIL"
        print(json.dumps({
            "verdict": verdict,
            "next_action": JSON_PASS_ACTION if verdict == "PASS" else JSON_FAIL_ACTION,
            "checks": rows,
        }, indent=2))
    else:
        for result in results:
            print(result.line())
        failed = sum(not r.ok for r in results)
        print(f"cutover acceptance probes: {len(results) - failed}/{len(results)} checks passed")
    if evidence_error is not None:
        if not args.json:
            print(f"cutover acceptance probes failed: evidence not written "
                  f"({evidence_error})")
        return 1
    if not passed:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
