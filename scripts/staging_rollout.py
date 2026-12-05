#!/usr/bin/env python3
"""Fail-closed staging gate for Wrangler 4.168.0's rolling Containers API.

Only allowlisted provenance is persisted/printed. API configurations and error
bodies can contain secrets: never print them, including in exception messages.
"""
import argparse
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import tomllib
from urllib.error import HTTPError, URLError
from urllib.request import Request

from build_identity import (UNSTAMPED, is_build_id_shape, is_build_revision_shape,
                            is_deploy_id_shape, parse_deploy_id)

from script_intake import (
    decode_legacy_json,
    no_redirect_opener,
    read_with_overflow,
    unique_object as _unique_json_object,
)

WORKER = "two-bot-next-staging"
APPLICATION = "two-bot-next-twobotcontainer-staging"
CLASS = "TwoBotContainer"
WRANGLER = "4.168.0"
VERSION_PROBES = (["--version"], ["-v"])
LIMIT = 100
MAX_BODY = 2 * 1024 * 1024
# Cloudflare rejects the default "Python-urllib/x.y" agent at the edge with 403 (error 1010),
# so an explicit agent is required for the gate to see the Worker at all.
USER_AGENT = "two-bot-next-staging-rollout/1.0"
# Consecutive fully-passing verify passes required before a completed rollout
# whose only deviation is a `LAG_COUNTS` instance-counter shape is accepted. Each pass re-checks every identity and
# runtime probe; any non-passing poll resets the streak.
ACTIVE_LAG_CONFIRMATIONS = 2
# Polls tolerated while a completed rollout's target image is not yet reflected
# by the application listing. The listing is read separately from the rollout
# record and can trail it right after a deploy. A mismatch is accepted only when
# the pinned rollout plus exact-build /readyz and /health probes prove the new
# build is serving; otherwise persistent staleness fails as drift. A poll cycle
# runs about 11s in CI (5s sleep plus the control-plane reads), so 24 polls is
# roughly 4.5 minutes. Stale polls only count once the rollout completes while
# the verify deadline runs from the start; either the poll cap or the deadline
# ends a mismatch that never clears (see `IMAGE_DRIFT_DIAGNOSTIC_SECONDS`).
# Twelve (about 2.5 minutes) sat in the middle
# of the observed lag: on 10-05..10-07 completed verify steps ran up to 192s while
# eight runs with a healthy, exact-build container failed at 129-186s.
APPLICATION_IMAGE_STALE_POLLS = 24
# Extra time after the verify deadline for the control-plane read behind the
# drift diagnostic, including when an in-flight poll read reaches the deadline.
# It cannot accept a rollout; it only labels the failure.
IMAGE_DRIFT_DIAGNOSTIC_SECONDS = 15
# Fence and unavailability reasons /readyz can actually return
# (wrangler/src/ownership.ts OwnershipRefused reasons surfaced as the 503
# `reason`, plus the container probe's 500 `error_class`). `deployment_id_missing`
# is the outer Worker version-identity fence (index.ts /readyz forward);
# `operation_failed` is refused()'s fallback for non-OwnershipRefused errors.
# `epoch_conflict` is defensive only: the fence answers it with 409 on the
# control path, and Client.request keeps only /readyz JSON 500/503 bodies, so a
# live 409 arrives bodyless and carries no token. The parser still recognises
# it wherever a report reaches it, per this slice's fixed set.
READINESS_TOKENS = frozenset({
    "ownership_fenced", "not_owner", "container_unavailable", "epoch_conflict",
    "shutdown_unconfirmed", "storage_unavailable", "storage_invalid",
    "deployment_id_missing", "operation_failed",
})
VERIFY_TIMEOUT_SECONDS = 600
API_TRANSPORT_BACKOFF_SECONDS = (0.25, 0.5)
MAX_TIMEOUT_DIAGNOSTIC_SECONDS = 3600
TOKEN = re.compile(r"[a-z0-9_]{1,32}")
UUID = r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"
IMAGE = rf"registry\.cloudflare\.com/[^/@\s]+/{APPLICATION}@sha256:[0-9a-f]{{64}}"


# CPython's old default recursion limit, which bounded the C JSON decoder.
MAX_JSON_DEPTH = 1000


def _loads_bounded(raw, **kwargs):
    return decode_legacy_json(raw, max_depth=MAX_JSON_DEPTH, **kwargs)


class GateError(Exception):
    """Fixed diagnostic class only; never constructed from upstream text.

    `detail` is optional and may only come from `receipt_shape` (allowlisted
    record-type counts and version fields).
    """

    def __init__(self, code, detail=None):
        super().__init__(code)
        self.detail = detail


def require(condition, code, detail=None):
    if not condition:
        raise GateError(code, detail)


def identifier(value):
    # Application/rollout IDs are opaque strings; DO namespaces are hex IDs,
    # not Worker-version UUIDs. Restrict path syntax, not their undocumented shape.
    require(isinstance(value, str) and re.fullmatch(r"[A-Za-z0-9_-]{1,128}", value), "invalid_identity")
    return value


def timestamp(value):
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
        require(parsed.tzinfo is not None, "invalid_timestamp")
        return parsed.timestamp()
    except (ValueError, TypeError, AttributeError):
        raise GateError("invalid_timestamp") from None


def sequence(value):
    require(isinstance(value, list), "invalid_api_schema")
    return value


def mapping(value):
    require(isinstance(value, dict), "invalid_api_schema")
    return value


def number(value):
    require(type(value) is int and value >= 0, "invalid_api_schema")
    return value


class Client:
    def __init__(self, account, token, deadline=None):
        require(isinstance(account, str) and re.fullmatch(r"[0-9a-f]{32}", account), "invalid_account")
        require(bool(token), "missing_api_token")
        self.base = f"https://api.cloudflare.com/client/v4/accounts/{account}"
        self.token = token
        self.deadline = deadline
        # Last allowlisted state seen by verify; printed only on rollout_timeout.
        self.observation = None
        self.zero_instance_polls = 0
        self.zero_instance_first = None
        self.zero_instance_last = None
        self.opener = no_redirect_opener()

    def stop_staging(self, url, version, revision):
        """Use the deploy checkout's redacting client; never probe or renew here."""
        timeout = min(50, self.deadline - time.monotonic())
        require(timeout > 0, "rollout_timeout")
        keys = ("PATH", "OWNERSHIP_CONTROL_TOKEN", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT",
                "STAGING_USE_EXPIRES_AT", "STAGING_USE_RECEIPT")
        env = {key: os.environ[key] for key in keys if key in os.environ}
        env.update(STAGING_WORKER_URL=url, STAGING_USE_DEPLOYMENT=version, STAGING_USE_SHA=revision,
                   STAGING_STOP_TIMEOUT_MS=str(int(timeout * 1000)))
        script = Path(__file__).resolve().parents[1] / "wrangler/scripts/staging-use.mjs"
        try:
            result = subprocess.run(["node", str(script), "stop"], env=env, timeout=timeout)
        except (OSError, subprocess.TimeoutExpired):
            raise GateError("staging_stop_unconfirmed") from None
        require(result.returncode == 0, "staging_stop_unconfirmed")

    def request(self, url, authenticated=False):
        timeout = 10 if self.deadline is None else min(10, self.deadline - time.monotonic())
        require(timeout > 0, "rollout_timeout")
        headers = {"Cache-Control": "no-cache", "User-Agent": USER_AGENT}
        if authenticated:
            headers["Authorization"] = f"Bearer {self.token}"
        request = Request(url, headers=headers)
        try:
            with self.opener.open(request, timeout=timeout) as response:
                body = read_with_overflow(response, MAX_BODY)
                require(len(body) <= MAX_BODY, "response_too_large")
                return response.status, response.headers, body
        except HTTPError as error:
            # Preserve the distinct verdict for redirects that urllib could
            # otherwise follow. Missing or unsupported targets remain HTTP errors.
            if (error.code in (301, 302, 303, 307, 308)
                    and error.url == request.full_url and error.headers is not None
                    and ("location" in error.headers or "uri" in error.headers)):
                error.close()
                raise GateError("unexpected_redirect") from None
            # Even Cloudflare's error envelope may include configuration values.
            if authenticated:
                raise GateError("api_http_failure") from None
            # Readiness diagnostics may inspect only JSON 500/503 bodies; the
            # allowlisted token parser below prevents upstream text from logging.
            headers = error.headers if error.headers is not None else {}
            media = (headers.get("content-type") or "").split(";")[0].strip().lower()
            if url.endswith("/readyz") and error.code in (500, 503) and media == "application/json":
                try:
                    body = read_with_overflow(error, MAX_BODY)
                except (OSError, ValueError):
                    return error.code, {}, b""
                if len(body) <= MAX_BODY:
                    return error.code, headers, body
            return error.code, {}, b""
        except (URLError, TimeoutError, OSError):
            if authenticated:
                raise GateError("api_transport_failure") from None
            return 0, {}, b""

    def api(self, path):
        for attempt in range(len(API_TRANSPORT_BACKOFF_SECONDS) + 1):
            try:
                status, _, body = self.request(self.base + path, authenticated=True)
            except GateError as error:
                if str(error) != "api_transport_failure":
                    raise
                if attempt == len(API_TRANSPORT_BACKOFF_SECONDS):
                    raise GateError("api_transport_failure") from None
                delay = API_TRANSPORT_BACKOFF_SECONDS[attempt]
                if self.deadline is not None:
                    delay = min(delay, self.deadline - time.monotonic())
                    require(delay > 0, "rollout_timeout")
                time.sleep(delay)
                continue
            require(status == 200, "api_http_failure")
            data = decode(body)
            require(mapping(data).get("success") is True and "result" in data, "api_failure")
            return data["result"]


class DuplicateKeyError(ValueError):
    """A JSON object repeats a key; the message never carries key/value data."""


def _reject_duplicate_keys(pairs):
    return _unique_json_object(pairs, error=DuplicateKeyError)


def decode(body):
    try:
        return _loads_bounded(body, object_pairs_hook=_reject_duplicate_keys)
    except (ValueError, UnicodeError, RecursionError):
        # Excessively nested input exhausts the decoder's recursion budget
        # below MAX_BODY; classify it as invalid_json like any malformed body.
        raise GateError("invalid_json") from None


def application(client):
    apps = sequence(client.api("/containers/applications"))
    candidates = [mapping(app) for app in apps if mapping(app).get("name") == APPLICATION]
    require(len(candidates) == 1, "application_identity_missing_or_ambiguous")
    app = candidates[0]
    identifier(app.get("id"))
    identifier(mapping(app.get("durable_objects")).get("namespace_id"))
    return app


def rollouts(client, app_id):
    rows = sequence(client.api(f"/containers/applications/{identifier(app_id)}/rollouts?limit={LIMIT}"))
    # The pinned API exposes a `last` input but no verified next-cursor contract.
    # A saturated page is not evidence of a complete before/after snapshot.
    # Live note: the endpoint returns at most 50 rows despite limit=100
    # (retention ~31h seen 10-04 19:43Z to 10-06 03:09Z), so this guard never
    # fires on live traffic. Callers treat an absent id as unproven and
    # re-derive pins from a live read (distance-1 rule) instead of relying
    # on this page being complete.
    require(len(rows) < LIMIT, "rollout_snapshot_truncated")
    ids = [identifier(mapping(row).get("id")) for row in rows]
    require(len(ids) == len(set(ids)), "duplicate_rollout_identity")
    return rows


def command_line(row):
    args = row.get("command_line_args")
    return args if isinstance(args, list) and all(isinstance(arg, str) for arg in args) else None


def wrangler_sessions(records):
    # Wrangler appends one session record per invocation, and wrangler-action
    # probes `wrangler --version` before it deploys. Accept those probes, but
    # only from the pinned version, and demand exactly one deploy invocation.
    sessions = [row for row in records if row.get("type") == "wrangler-session"]
    require(all(row.get("version") == 1 and row.get("wrangler_version") == WRANGLER
                for row in sessions), "wrong_wrangler_receipt")
    deploys = [row for row in sessions if (command_line(row) or [None])[0] == "deploy"]
    require(len(deploys) == 1, "wrong_wrangler_receipt")
    require(all(row is deploys[0] or command_line(row) in VERSION_PROBES for row in sessions),
            "wrong_wrangler_receipt")


SAFE_TYPE = re.compile(r"[a-z][a-z0-9_-]{0,31}")
SAFE_FIELD = re.compile(r"[0-9]{1,4}(?:\.[0-9]{1,4}){0,3}(?:-[A-Za-z0-9.]{1,16})?")


def session_kind(row):
    """Classify a `wrangler-session` without echoing its arguments.

    Returns one of "deploy", "probe" or "other"; only the counts are printed.
    """
    args = command_line(row)
    if args is not None and args[:1] == ["deploy"]:
        return "deploy"
    if args in VERSION_PROBES:
        return "probe"
    return "other"


def receipt_shape(records):
    """Allowlisted failure diagnostic: record-type counts and session version fields.

    Never includes `command_line_args`, log paths, timestamps, IDs or any other value.
    """
    def field(value):
        # bool is an int subclass; only plain small integers and version-like strings print.
        if type(value) is int and 0 <= value <= 9999 or isinstance(value, str) and SAFE_FIELD.fullmatch(value):
            return str(value)
        return "invalid"

    counts = {}
    for row in records:
        kind = row.get("type")
        kind = kind if isinstance(kind, str) and SAFE_TYPE.fullmatch(kind) else "other"
        counts[kind] = counts.get(kind, 0) + 1
    sessions = [row for row in records if row.get("type") == "wrangler-session"]
    kinds = [session_kind(row) for row in sessions]
    shape = ("records " + (",".join(f"{kind}={counts[kind]}" for kind in sorted(counts)) or "none")
             + "; sessions " + (",".join(f"{kind}={kinds.count(kind)}"
                                         for kind in ("deploy", "probe", "other")) or "none")
             + "; " + (" ".join(f"v{field(row.get('version'))}/wrangler-{field(row.get('wrangler_version'))}"
                                for row in sessions) or "none"))
    return shape


def deploy_version(records, started):
    # The session rule itself lives in `wrangler_sessions()` (kept verbatim);
    # failures are re-raised with the allowlisted receipt shape attached.
    detail = receipt_shape(records)
    try:
        wrangler_sessions(records)
    except GateError as error:
        raise GateError(str(error), detail) from None
    rows = [row for row in records if row.get("type") == "deploy"]
    require(len(rows) == 1, "deploy_receipt_missing_or_ambiguous", detail)
    row = rows[0]
    checks = {"version": row.get("version") == 1, "worker": row.get("worker_name") == WORKER,
              "environment": row.get("wrangler_environment") == "staging",
              "not_overridden": row.get("worker_name_overridden") is False}
    require(all(checks.values()), "wrong_deploy_receipt",
            detail + "; deploy " + " ".join(f"{name}={'ok' if ok else 'bad'}" for name, ok in checks.items()))
    require(timestamp(row.get("timestamp")) >= started, "stale_deploy_receipt")
    version = identifier(row.get("version_id"))
    require(re.fullmatch(UUID, version), "invalid_worker_version")
    return version


def image_receipt(tags, details, version, revision, build_id, deploy_id):
    prefix = version.split("-")[0]
    pattern = rf"registry\.cloudflare\.com/[^/@\s]+/{APPLICATION}:{prefix}"
    selected = [tag for tag in tags if re.fullmatch(pattern, tag)]
    require(len(selected) == 1, "image_tag_missing_or_ambiguous")
    require(details.get("revision") == revision and details.get("build_id") == build_id
            and details.get("deploy_id") == deploy_id,
            "image_build_mismatch")
    digests = [digest for digest in sequence(details.get("digests"))
               if isinstance(digest, str) and re.fullmatch(IMAGE, digest)]
    require(len(digests) == 1 and digests[0].split("@")[0] == selected[0].rsplit(":", 1)[0],
            "image_digest_missing_or_ambiguous")
    return digests[0]


def docker_image(version, revision, build_id, deploy_id):
    def docker(*args):
        try:
            result = subprocess.run(["docker", *args], capture_output=True, timeout=20, check=True)
            require(len(result.stdout) <= MAX_BODY, "response_too_large")
            return result.stdout
        except (OSError, subprocess.SubprocessError):
            raise GateError("image_inspection_failed") from None

    tags = docker("image", "ls", "--format", "{{.Repository}}:{{.Tag}}").decode().splitlines()
    pattern = rf"registry\.cloudflare\.com/[^/@\s]+/{APPLICATION}:{version.split('-')[0]}"
    matches = [tag for tag in tags if re.fullmatch(pattern, tag)]
    require(len(matches) == 1, "image_tag_missing_or_ambiguous")
    # Inspect only the three non-secret labels and RepoDigests, never Config.Env.
    format_string = ('{"revision":{{json (index .Config.Labels "org.opencontainers.image.revision")}},'
                     '"build_id":{{json (index .Config.Labels "com.togetherweown.build-id")}},'
                     '"deploy_id":{{json (index .Config.Labels "com.togetherweown.deploy-id")}},'
                     '"digests":{{json .RepoDigests}}}')
    details = mapping(decode(docker("image", "inspect", matches[0], "--format", format_string)))
    return image_receipt(tags, details, version, revision, build_id, deploy_id)


BASELINE_IDENTITY = re.compile(r"[A-Za-z0-9_-]{1,128}")
BASELINE_REVISION = re.compile(r"[0-9a-f]{40}")
BASELINE_BUILD_ID = re.compile(r"[0-9]+-[0-9]+")


def validate_baseline(baseline):
    """Refuse a malformed local baseline receipt before anyone acts on it.

    Mirrors `ProvenanceReceipt.__post_init__`: every member is type- and
    shape-checked, and any failure raises the single fixed token
    `invalid_baseline_receipt` with no upstream text. In particular
    `rollout_ids` must be a list of identifier-shaped strings — a string
    would silently flip `select_rollout`'s membership test from list- to
    substring-matching. Valid receipts pass through untouched.
    """
    require(isinstance(baseline, dict), "invalid_baseline_receipt")
    started = baseline.get("started")
    require(isinstance(started, (int, float)) and not isinstance(started, bool),
            "invalid_baseline_receipt")
    # `prepare` writes `started=time.time()`, always finite and positive. A
    # hand-edited zero/negative value would accept pre-baseline rollouts as
    # new; NaN/inf would fail later under a misleading stale token. Only
    # floats take the finiteness check: math.isfinite() raises OverflowError
    # on ints beyond the float range instead of returning False.
    require(started > 0 and (isinstance(started, int) or math.isfinite(started)),
            "invalid_baseline_receipt")
    for member in ("application_id", "namespace_id"):
        value = baseline.get(member)
        require(isinstance(value, str) and BASELINE_IDENTITY.fullmatch(value),
                "invalid_baseline_receipt")
    revision = baseline.get("revision")
    require(isinstance(revision, str) and BASELINE_REVISION.fullmatch(revision),
            "invalid_baseline_receipt")
    build_id = baseline.get("build_id")
    require(isinstance(build_id, str) and BASELINE_BUILD_ID.fullmatch(build_id),
            "invalid_baseline_receipt")
    deploy_id = baseline.get("deploy_id")
    require(is_deploy_id_shape(deploy_id), "invalid_baseline_receipt")
    rollout_ids = baseline.get("rollout_ids")
    require(isinstance(rollout_ids, list), "invalid_baseline_receipt")
    for member in rollout_ids:
        require(isinstance(member, str) and BASELINE_IDENTITY.fullmatch(member),
                "invalid_baseline_receipt")
    return baseline


def select_rollout(rows, baseline, image):
    baseline = validate_baseline(baseline)
    candidates = []
    for row in rows:
        row = mapping(row)
        if identifier(row.get("id")) in baseline["rollout_ids"]:
            continue
        require(timestamp(row.get("created_at")) >= baseline["started"], "stale_new_rollout")
        require(mapping(row.get("target_configuration")).get("image") == image,
                "competing_rollout")
        candidates.append(row)
    require(len(candidates) <= 1, "ambiguous_new_rollout")
    return candidates[0] if candidates else None


def _rollout_shape(row, image, target_version):
    """Shared identity and shape checks for a pinned rollout row.

    Returns None while the rollout has not completed, otherwise the
    (instance counts, progress-converged) pair. Every fail-closed `require`
    matches `converged`, so identity drift, replaced rollouts and malformed
    schemas fail identically on both acceptance paths.
    """
    row = mapping(row)
    require(row.get("strategy") == "rolling" and row.get("kind") == "full_auto",
            "unsupported_rollout_profile")
    require(number(row.get("target_version")) == target_version
            and mapping(row.get("target_configuration")).get("image") == image, "rollout_identity_drift")
    status = row.get("status")
    require(status not in ("replaced", "reverted"), "rollout_replaced_or_reverted")
    require(status in ("pending", "progressing", "completed"), "unknown_rollout_status")
    if status != "completed":
        return None
    # `current_*` describes the BEFORE version, even after completion; it is
    # not an acknowledgement of the target. Verify the application separately.
    number(row.get("current_version"))
    mapping(row.get("current_configuration"))
    health = mapping(mapping(row.get("health")).get("instances"))
    counts = {key: number(health.get(key)) for key in ("active", "healthy", "failed", "starting", "scheduling")}
    progress = mapping(row.get("progress"))
    steps = sequence(row.get("steps"))
    require(all(mapping(step).get("status") == "completed" for step in steps), "rollout_steps_incomplete")
    total_steps = number(progress.get("total_steps"))
    require(total_steps > 0 and len(steps) == total_steps
            and number(progress.get("current_step")) <= total_steps, "invalid_rollout_progress")
    total = number(progress.get("total_instances"))
    updated = number(progress.get("updated_instances"))
    return counts, total == updated == 1


def converged(row, image, target_version):
    shape = _rollout_shape(row, image, target_version)
    if shape is None:
        return False
    counts, progress_ok = shape
    return (counts == {"active": 1, "healthy": 1, "failed": 0, "starting": 0, "scheduling": 0}
            and progress_ok)


# Control-plane counter shapes that differ from `converged` only in how Cloudflare
# reports one serving instance: `active` still reading 0 right after the rollout,
# or, under durable_object scheduling, the in-use instance counted `active` but
# not `healthy` (observed steady state while the exact build served ready).
LAG_COUNTS = (
    {"active": 0, "healthy": 1, "failed": 0, "starting": 0, "scheduling": 0},
    {"active": 1, "healthy": 0, "failed": 0, "starting": 0, "scheduling": 0},
)


def active_lag(row, image, target_version):
    """A completed rollout identical to `converged` except for one of the
    `LAG_COUNTS` counter shapes. Only `verify` consults this, and only as a
    provisional pass that still needs consecutive fully-passing exact-version
    runtime probes before acceptance.
    """
    shape = _rollout_shape(row, image, target_version)
    if shape is None:
        return False
    counts, progress_ok = shape
    return counts in LAG_COUNTS and progress_ok


def stopped_rollout_configured(row, image, target_version):
    """A fully applied configuration with no live instance behind the fence."""
    shape = _rollout_shape(row, image, target_version)
    if shape is None:
        return False
    counts, progress_ok = shape
    return progress_ok and all(count == 0 for count in counts.values())


def worker_namespace(client, version):
    data = mapping(client.api(f"/workers/scripts/{WORKER}/versions/{identifier(version)}"))
    bindings = sequence(mapping(data.get("resources")).get("bindings"))
    matches = [mapping(binding) for binding in bindings
               if mapping(binding).get("type") == "durable_object_namespace"
               and binding.get("class_name") == CLASS and binding.get("name") == "TWO_BOT"]
    require(len(matches) == 1, "worker_namespace_missing_or_ambiguous")
    return identifier(matches[0].get("namespace_id"))


def active_worker(client, version):
    data = mapping(client.api(f"/workers/scripts/{WORKER}/deployments"))
    deployments = sequence(data.get("deployments"))
    require(bool(deployments), "worker_deployment_missing")
    versions = sequence(mapping(deployments[0]).get("versions"))
    require(len(versions) == 1 and mapping(versions[0]).get("version_id") == version
            and versions[0].get("percentage") == 100, "worker_version_not_active")


def runtime_ready(status, headers, body, version, revision, build_id, deploy_id):
    if status != 200:
        return False
    # Unknown/mismatched identities never pass, even for a healthy old process.
    require(headers.get("x-two-worker-version") == version, "serving_worker_mismatch")
    report = mapping(decode(body))
    require(report.get("build_revision") == revision and report.get("build_id") == build_id
            and report.get("deploy_id") == deploy_id,
            "serving_image_mismatch")
    components = sequence(report.get("components"))
    return bool(components) and all(isinstance(part, list) and len(part) == 2 and part[1] == "ready"
                                   for part in components)


def save_forward_mismatch(args, code, headers, body, version, baseline, pinned, image,
                          rollout_observed_at, sample_received_at):
    """Retain only bounded identities, never probe text or configurations."""
    sidecar = Path(args.evidence).with_suffix(".readyz-mismatch.json")
    # Replacing a directory symlink could break paths to both inputs.
    if sidecar.is_symlink():
        raise ValueError("mismatch evidence destination is a symlink")
    if sidecar.exists() and any(sidecar.samefile(path) for path in (args.receipt, args.output)):
        raise ValueError("mismatch evidence aliases a verification input")
    missing = object()

    def field(value, valid):
        if value is missing:
            return "absent"
        return value if isinstance(value, str) and valid(value) else "invalid"

    def singleton_header(name, valid):
        if hasattr(headers, "get_all") and len(headers.get_all(name, [])) > 1:
            return "invalid"
        return field(headers.get(name, missing), valid)

    def utc(seconds):
        return datetime.fromtimestamp(seconds, timezone.utc).isoformat(timespec="milliseconds")

    try:
        report = mapping(decode(body))
    except GateError:
        # The Worker identity check can fail before the gate reads the body.
        report = dict.fromkeys(("build_revision", "build_id", "deploy_id"), None)
    compiled_fields = {
        "build_revision": ("revision", is_build_revision_shape),
        "build_id": ("build_id", is_build_id_shape),
        "deploy_id": ("deploy_id", is_deploy_id_shape),
    }
    expected = {"worker_version": version}
    observed = {"worker_version": singleton_header("x-two-worker-version", re.compile(UUID).fullmatch)}
    for key, (baseline_key, valid) in compiled_fields.items():
        expected[key] = field(baseline[baseline_key], valid)
        observed[key] = field(report.get(key, missing), lambda value: value == UNSTAMPED or valid(value))

    target_version = pinned["target_version"]  # already checked as a nonnegative int
    record = {
        "error": code, "readyz_status": 200, "sample_received_at_utc": utc(sample_received_at),
        "run_id": field(os.environ.get("GITHUB_RUN_ID", missing), re.compile(r"[1-9][0-9]{0,19}").fullmatch),
        "run_attempt": field(os.environ.get("GITHUB_RUN_ATTEMPT", missing),
                             re.compile(r"[1-9][0-9]{0,19}").fullmatch),
        # Match the existing Worker/Rust correlation ID contract; do not mint one.
        "request_id": singleton_header("x-request-id", re.compile(r"[0-9A-HJKMNP-TV-Z]{26}").fullmatch),
        "expected": expected, "observed": observed,
        "control_plane": {
            "rollout_id": pinned["id"],  # already shape- and length-checked
            "rollout_completed_observed_at_utc": utc(rollout_observed_at),
            "target_version": target_version if target_version < 2**64 else "invalid",
            "target_image_digest": image.rsplit("@", 1)[1],  # checked by docker_image and the rollout gate
        },
    }
    # Stage privately on the same filesystem; publish only a complete record.
    with tempfile.TemporaryDirectory(dir=sidecar.parent, prefix=".readyz-mismatch-") as temporary:
        staged = Path(temporary) / "record.json"
        save(staged, record)
        os.replace(staged, sidecar)


def rollout_observation(row):
    # Fixed vocabulary and integers only; configurations never reach the log.
    status = row.get("status")
    parts = [f"rollout={status if status in ('pending', 'progressing', 'completed') else 'unknown'}"]
    health = row.get("health")
    instances = health.get("instances") if isinstance(health, dict) else None
    if isinstance(instances, dict):
        counts = [f"{key}:{instances[key]}" for key in ("active", "healthy", "failed", "starting", "scheduling")
                  if type(instances.get(key)) is int]
        parts.append("instances=" + ",".join(counts))
    return " ".join(parts)


def completed_zero_instance_rollout(row):
    if not isinstance(row, dict) or row.get("status") != "completed":
        return False
    health = row.get("health")
    instances = health.get("instances") if isinstance(health, dict) else None
    keys = ("active", "healthy", "failed", "starting", "scheduling")
    return (isinstance(instances, dict)
            and all(type(instances.get(key)) is int and instances[key] == 0 for key in keys))


def gateway_failure(report):
    # The bot's fixed phase/class for a failed gateway task, as `phase:class`;
    # anything that is not two strict tokens is dropped, never echoed.
    failure = report.get("gateway_failure")
    if not isinstance(failure, dict):
        return None
    parts = [failure.get("phase"), failure.get("class")]
    if all(isinstance(part, str) and TOKEN.fullmatch(part) for part in parts):
        return ":".join(parts)
    return None


def runtime_observation(status, headers, body, version, revision, build_id, deploy_id):
    # Only component names/states that fit a strict token are echoed; the probe
    # body and headers are service output and are otherwise discarded.
    parts = [f"readyz={status}"]
    try:
        report = mapping(decode(body))
    except GateError:
        parts.append("body=unreadable")
        return " ".join(parts)
    try:
        raw = sequence(report.get("components"))
        components = [f"{part[0]}:{part[1]}" for part in raw
                      if isinstance(part, list) and len(part) == 2
                      and all(isinstance(item, str) and TOKEN.fullmatch(item) for item in part)]
        parts.append("components=" + ",".join(components))
    except GateError:
        pass
    parts.append("identity=" + readiness_identity(headers, report, version, revision, build_id,
                                                       deploy_id))
    token = readiness_token(report)
    if token:
        parts.append(f"token={token}")
    failure = gateway_failure(report)
    if failure:
        parts.append("gateway_failure=" + failure)
    return " ".join(parts)


def readiness_identity(headers, report, version, revision, build_id, deploy_id):
    worker = headers.get("x-two-worker-version")
    if not isinstance(report, dict):
        return "mismatch" if worker is not None and worker != version else "absent"
    observed = (worker, report.get("build_revision"), report.get("build_id"), report.get("deploy_id"))
    expected = (version, revision, build_id, deploy_id)
    if any(value is not None and value != target for value, target in zip(observed, expected)):
        return "mismatch"
    if any(value is None for value in observed):
        return "absent"
    return "match"


def readiness_token(report):
    if not isinstance(report, dict):
        return None
    candidates = [report.get("reason"), report.get("error_class"), report.get("error")]
    fenced = report.get("ownership_fenced")
    if isinstance(fenced, dict):
        candidates.extend((fenced.get("reason"), fenced.get("error")))
    for candidate in candidates:
        if isinstance(candidate, str) and candidate in READINESS_TOKENS:
            return candidate
    return None


def zero_instance_readiness_observation(status, headers, report, version, revision, build_id,
                                          deploy_id):
    if readiness_identity(headers, report, version, revision, build_id, deploy_id) != "match":
        return None
    components = report.get("components")
    if not isinstance(components, list):
        return None
    names = ("process", "gateway", "database", "token_invalid")
    states = ("ready", "starting", "down")
    state_rank = {"ready": 0, "starting": 1, "down": 2}
    observed = {}
    for component in components:
        if (isinstance(component, list) and len(component) == 2
                and component[0] in names and component[1] in states):
            previous = observed.get(component[0])
            if previous is None or state_rank[component[1]] > state_rank[previous]:
                observed[component[0]] = component[1]
    if not observed:
        return None
    status_code = status if type(status) is int and 0 <= status <= 599 else "unknown"
    safe_components = ",".join(f"{name}:{observed[name]}" for name in names if name in observed)
    parts = [f"readyz={status_code}", "identity=match", "components=" + safe_components]
    failure = gateway_failure(report)
    if failure:
        parts.append("gateway_failure=" + failure)
    return " ".join(parts)


def summary_observation(diagnostic):
    # The first/last summary keeps status, identity, components and token; the
    # per-poll gateway_failure stays on the live observation only, so a failure
    # seen on an early poll cannot look current after a later poll cleared it.
    return " ".join(part for part in (diagnostic or "").split(" ")
                    if not part.startswith("gateway_failure="))


def record_zero_instance_timeout(client, row, verification_started):
    if (not completed_zero_instance_rollout(row) or not client.observation
            or " reason=zero_instances" in client.observation):
        return
    elapsed = min(MAX_TIMEOUT_DIAGNOSTIC_SECONDS,
                  max(0, int(time.monotonic() - verification_started)))
    details = ""
    if client.zero_instance_polls:
        first = summary_observation(client.zero_instance_first).replace(" ", ",")
        last = summary_observation(client.zero_instance_last).replace(" ", ",")
        details = (f" polls={client.zero_instance_polls} first={first} last={last}")
    client.observation += f" phase=rollout reason=zero_instances elapsed_s={elapsed}{details}"


def unconverged_readiness(client, url, version, revision, build_id, deploy_id, zero_instances):
    # Best effort from the existing readiness probe; logs contain only status,
    # identity class and fixed tokens, never upstream text or identifiers.
    status, headers, body = client.request(url + "/readyz")
    status_code = status if type(status) is int and 0 <= status <= 599 else "unknown"
    try:
        report = mapping(decode(body))
    except GateError:
        report = None
    identity = readiness_identity(headers, report, version, revision, build_id, deploy_id)
    parts = [f"readyz={status_code}", f"identity={identity}"]
    token = readiness_token(report)
    if token:
        parts.append(f"token={token}")
    if identity != "match":
        return None, " ".join(parts)
    failure = gateway_failure(report)
    diagnostic = (zero_instance_readiness_observation(
        status, headers, report, version, revision, build_id, deploy_id) if zero_instances else None)
    return failure, diagnostic or " ".join(parts)


def staging_url():
    url = os.environ.get("STAGING_URL", "").rstrip("/")
    # Staging deploy job only; no production fallback or credentialed URLs.
    require(re.fullmatch(r"https://two-bot-next-staging\.[a-z0-9-]+\.workers\.dev", url),
            "invalid_staging_url")
    return url


def save(path, value):
    Path(path).write_text(json.dumps(value, indent=2) + "\n")


DEPLOY_ENV_VAR = "TWO_DEPLOY_ENV"
GATEWAY_FAIL_INJECTION_VAR = "TWO_GATEWAY_READINESS_FAIL_INJECTION"
# Worker-edge span lines log this SHA as `release` (same commit as the
# container image). Generated-only: a committed value would go stale, so the
# committed TOML must never carry it (like the drill switch above).
CONTAINER_RELEASE_VAR = "CONTAINER_RELEASE"
VOICE_STALL_FAULT_VAR = "TWO_VOICE_STALL_FAULT_INJECTION"
UNPAIRED_FAULT_VAR = "TWO_GATEWAY_UNPAIRED_FAULT_INJECTION"


def apply_gateway_fail_injection(config, enabled):
    """Stage the rollback-drill injection in the GENERATED config only.

    The committed TOML may never carry the switch or a deploy-env marker
    outside staging (wrangler/scripts/check-env-bindings.py); this helper
    refuses such a source again so a hand-generated config cannot smuggle
    either past CI. When `enabled`, the staging fence marker must already
    be exactly "staging" and only the staging vars of the generated config
    gain the switch — top-level, production and every other environment
    stay untouched, and the checked-in file is never modified. When not
    enabled nothing is added, so a plain push deploy is byte-identical in
    behavior to before the drill existed.
    """
    envs = config.get("env") or {}
    tables = [("top-level", config.get("vars") or {})]
    tables += [(name, (env or {}).get("vars") or {}) for name, env in envs.items()]
    for _name, variables in tables:
        require(GATEWAY_FAIL_INJECTION_VAR not in variables,
                "gateway_fail_injection_in_source_config")
    for name, variables in tables:
        if name != "staging":
            require(DEPLOY_ENV_VAR not in variables, "deploy_env_outside_staging")
    if not enabled:
        return
    staging = mapping(mapping(config.get("env")).get("staging"))
    variables = staging.get("vars")
    require(isinstance(variables, dict) and variables.get(DEPLOY_ENV_VAR) == "staging",
            "gateway_fail_injection_fence_missing")
    variables[GATEWAY_FAIL_INJECTION_VAR] = "1"


def apply_remediation_fault_injection(config, voice_stall, unpaired_disconnect):
    """Stage the remediation-drill switches in the GENERATED config only.

    Same fence as the rollback-drill helper above: the committed TOML may
    never carry either switch (wrangler/scripts/check-env-bindings.py), and
    this helper refuses such a source again so a hand-generated config cannot
    smuggle either past CI. When armed, the staging fence marker must already
    be exactly "staging" and only the staging vars of the generated config
    gain the requested switches — top-level, production and every other
    environment stay untouched, and the checked-in file is never modified.
    When neither drill is requested nothing is added, so a plain push deploy
    is byte-identical in behavior to before the injector existed.
    """
    envs = config.get("env") or {}
    tables = [("top-level", config.get("vars") or {})]
    tables += [(name, (env or {}).get("vars") or {}) for name, env in envs.items()]
    for _name, variables in tables:
        require(VOICE_STALL_FAULT_VAR not in variables,
                "remediation_fault_in_source_config")
        require(UNPAIRED_FAULT_VAR not in variables,
                "remediation_fault_in_source_config")
    for name, variables in tables:
        if name != "staging":
            require(DEPLOY_ENV_VAR not in variables, "deploy_env_outside_staging")
    if not voice_stall and not unpaired_disconnect:
        return
    staging = mapping(mapping(config.get("env")).get("staging"))
    variables = staging.get("vars")
    require(isinstance(variables, dict) and variables.get(DEPLOY_ENV_VAR) == "staging",
            "remediation_fault_fence_missing")
    if voice_stall:
        variables[VOICE_STALL_FAULT_VAR] = "1"
    if unpaired_disconnect:
        variables[UNPAIRED_FAULT_VAR] = "1"


def prepare(args, client):
    staging_url()
    revision = os.environ.get("STAGING_SOURCE_SHA", os.environ.get("GITHUB_SHA", ""))
    build_id = f"{os.environ.get('GITHUB_RUN_ID', '')}-{os.environ.get('GITHUB_RUN_ATTEMPT', '')}"
    deploy_id = os.environ.get("DEPLOY_ID", "")
    require(re.fullmatch(r"[0-9a-f]{40}", revision) and re.fullmatch(r"[0-9]+-[0-9]+", build_id)
            and is_deploy_id_shape(deploy_id),
            "invalid_build_identity")
    # The stamped ID must name this revision: an ID computed for another SHA
    # (a wiring mistake between the compute and prepare steps) refuses here,
    # not after the deploy, when the serving report cannot match it.
    require(parse_deploy_id(deploy_id)[2] == revision[:7], "invalid_build_identity")
    started = time.time()
    app = application(client)
    rows = rollouts(client, app["id"])
    require(all(mapping(row).get("status") in ("completed", "replaced", "reverted") for row in rows),
            "prior_rollout_in_flight")
    source = Path(args.config).resolve()
    config = tomllib.loads(source.read_text())
    require(config.get("name") == "two-bot-next", "wrong_staging_config")
    staging = mapping(mapping(config.get("env")).get("staging"))
    containers = sequence(staging.get("containers"))
    require(len(containers) == 1 and containers[0].get("class_name") == CLASS
            and containers[0].get("max_instances") == 1, "wrong_staging_config")
    require(mapping(staging.get("version_metadata")).get("binding") == "CF_VERSION_METADATA",
            "missing_worker_version_binding")
    config["main"] = str((source.parent / config["main"]).resolve())
    for container in [*config.get("containers", []), *[item for env in config["env"].values()
                                                     for item in env.get("containers", [])]]:
        container["image"] = str((source.parent / container["image"]).resolve())
        container["image_build_context"] = str(source.parent.parent)
    containers[0]["image_vars"] = {"BOT_BUILD_REVISION": revision, "BOT_BUILD_ID": build_id,
                                      "BOT_DEPLOY_ID": deploy_id}
    if image_context := getattr(args, "image_context", None):
        context = Path(image_context).resolve()
        containers[0]["image"] = str(context / "Dockerfile")
        containers[0]["image_build_context"] = str(context)
        del containers[0]["image_vars"]
    containers[0]["rollout_kind"] = "full_auto"
    # The Worker edge has no container probe, so edge span lines would log the
    # visible `unknown` bucket; stamping the same commit here lets them carry
    # the real release like the DO-side alert lines do.
    staging_vars = staging.setdefault("vars", {})
    require(isinstance(staging_vars, dict), "wrong_staging_config")
    staging_vars[CONTAINER_RELEASE_VAR] = revision
    # Rollback drill only: the dispatch-only workflow input reaches the
    # deployed build solely as this flag on the generated staging config.
    apply_gateway_fail_injection(config, bool(getattr(args, "inject_gateway_failure", False)))
    # Remediation drills only: the dispatch-only workflow inputs reach the
    # deployed build solely as these flags on the generated staging config.
    apply_remediation_fault_injection(config, bool(getattr(args, "inject_voice_stall", False)),
                                      bool(getattr(args, "inject_unpaired_disconnect", False)))
    save(args.deploy_config, config)
    save(args.receipt, {"started": started, "application_id": app["id"],
                        "namespace_id": app["durable_objects"]["namespace_id"],
                        "rollout_ids": [row["id"] for row in rows],
                        "revision": revision, "build_id": build_id, "deploy_id": deploy_id})
    # This path must be fresh: Wrangler appends NDJSON across sessions.
    require(not Path(args.output).exists(), "deploy_output_not_fresh")
    print("staging rollout baseline recorded")


def read_records(path):
    return [mapping(decode(line)) for line in Path(path).read_bytes().splitlines() if line.strip()]


def receipt(args, client=None):
    """Network-free: accept the Wrangler deploy receipt before ownership moves."""
    # Decoded-but-wrong shapes (a JSON list, null, a string) refuse with the
    # single baseline token; undecodable input still raises `invalid_json`
    # from `decode` first.
    baseline = validate_baseline(decode(Path(args.receipt).read_bytes()))
    version = deploy_version(read_records(args.output), baseline["started"])
    save(args.evidence, {"worker_version": version})
    print("wrangler deploy receipt accepted")


def image_drift_detail(client, app, row, image):
    """Fixed-vocabulary diagnostic for `application_image_drift`.

    Says where the application listing's image points relative to the pinned
    rollout (`target`, its pre-deploy `baseline`, or `other`) and whether a
    rollout created after the pinned one exists, with its target class. Tokens
    and integers only; digests, configurations and ids never reach the log.
    If a supplemental read fails, keep the listing tokens already collected;
    return None only when no diagnostic can be built.
    """
    def kind(candidate, before):
        return ("target" if candidate == image
                else "baseline" if candidate is not None and candidate == before else "other")

    parts = []
    try:
        before = mapping(row.get("current_configuration")).get("image")
        parts.append(f"listing_image={kind(mapping(app.get('configuration')).get('image'), before)}")
        version = app.get("version")
        target = number(row.get("target_version"))
        if type(version) is int:
            parts.append("app_version=" + ("equal" if version == target
                                            else "ahead" if version > target else "behind"))
        later = [mapping(item) for item in rollouts(client, app["id"])
                 if mapping(item).get("id") != row.get("id")
                 and timestamp(mapping(item).get("created_at")) > timestamp(row.get("created_at"))]
        parts.append(f"later_rollouts={len(later)}")
        if later:
            newest = max(later, key=lambda item: timestamp(item.get("created_at")))
            status = newest.get("status")
            parts.append("latest_later="
                         + (status if status in ("pending", "progressing", "completed", "replaced",
                                                 "reverted") else "unknown")
                         + ":" + kind(mapping(newest.get("target_configuration")).get("image"), before))
    except Exception:
        return " ".join(parts) or None
    return " ".join(parts) or None


def deadline_aware_read(client, read, app, row, image, drift_candidate, verification_started):
    """Classify stale-image drift and annotate an expired zero-instance poll."""
    try:
        return read()
    except GateError as error:
        if str(error) not in ("api_transport_failure", "rollout_timeout"):
            raise
        if time.monotonic() >= client.deadline:
            record_zero_instance_timeout(client, row, verification_started)
        if (time.monotonic() < client.deadline or not drift_candidate or app is None or row is None
                or mapping(app.get("configuration")).get("image") == image):
            raise
        if "gateway_failure=" in (client.observation or ""):
            raise GateError("rollout_timeout") from None
        client.deadline = time.monotonic() + IMAGE_DRIFT_DIAGNOSTIC_SECONDS
        raise GateError("application_image_drift", image_drift_detail(client, app, row, image)) from None


def verify(args, client):
    verification_started = time.monotonic()
    baseline = validate_baseline(decode(Path(args.receipt).read_bytes()))
    version = deploy_version(read_records(args.output), baseline["started"])
    image = docker_image(version, baseline["revision"], baseline["build_id"], baseline["deploy_id"])
    require(worker_namespace(client, version) == baseline["namespace_id"], "worker_namespace_changed")
    url = staging_url()
    pinned = None
    lag_streak = 0
    image_stale = 0
    listing_seen_target = False
    drift_candidate = False
    stopped_after_completion = False
    app = row = None
    while time.monotonic() < client.deadline:
        probed = False
        passed = False
        stale = False
        app = deadline_aware_read(
            client, lambda: application(client), app, row, image, drift_candidate, verification_started)
        require(app["id"] == baseline["application_id"]
                and app["durable_objects"]["namespace_id"] == baseline["namespace_id"], "application_identity_drift")
        listed_image = mapping(app.get("configuration")).get("image")
        listing_seen_target = listing_seen_target or listed_image == image
        if pinned is None:
            pinned = select_rollout(rollouts(client, app["id"]), baseline, image)
            client.observation = "no_new_rollout"
        if pinned is not None:
            path = f"/containers/applications/{app['id']}/rollouts/{identifier(pinned['id'])}"
            row = mapping(deadline_aware_read(
                client, lambda: client.api(path), app, row, image, drift_candidate, verification_started))
            require(row.get("id") == pinned["id"], "rollout_identity_drift")
            complete = converged(row, image, number(pinned.get("target_version")))
            lag = False if complete else active_lag(row, image, number(pinned.get("target_version")))
            client.observation = rollout_observation(row)
            if not (complete or lag):
                drift_candidate = False
                # An out-of-band Worker version (secret put outside the deploy)
                # invalidates the ownership record, so this rollout can never
                # converge: fail fast instead of burning the verify budget.
                deadline_aware_read(
                    client, lambda: active_worker(client, version), app, row, image,
                    drift_candidate, verification_started)
            stale = (complete or lag) and listed_image != image
            drift_candidate = stale
            if stale:
                image_stale += 1
                client.observation += f" application_image=stale polls={image_stale}"
            else:
                image_stale = 0
            # The application listing is eventually consistent and can remain on
            # its baseline image after the rollout and serving process converge.
            # The pinned rollout plus exact-build /readyz and /health probes are
            # the acceptance evidence; keep polling those while the listing lags.
            if complete or lag:
                rollout_observed_at = time.time()
                active_worker(client, version)
            # Shape/identity were validated above. Stop even with zero instances:
            # counters can lag, and an alarm can start the old process after grant.
            # Keep the finite grant, so rollback can still run if the stop fails.
            stopped_this_poll = row["status"] == "completed" and not stopped_after_completion
            if stopped_this_poll:
                client.stop_staging(url, version, baseline["revision"])
                stopped_after_completion = True
            if complete or lag:
                status, headers, body = client.request(url + "/readyz")
                sample_received_at = time.time()
                probed = True
                observed = "rollout=active_lag " if lag else "rollout=converged "
                client.observation = observed + runtime_observation(
                    status, headers, body, version, baseline["revision"], baseline["build_id"],
                    baseline["deploy_id"])
                if stale:
                    client.observation += f" application_image=stale polls={image_stale}"
                try:
                    ready = runtime_ready(status, headers, body, version, baseline["revision"],
                                          baseline["build_id"], baseline["deploy_id"])
                except GateError as error:
                    if str(error) in ("serving_worker_mismatch", "serving_image_mismatch"):
                        try:
                            save_forward_mismatch(args, str(error), headers, body, version, baseline,
                                                  pinned, image, rollout_observed_at, sample_received_at)
                        except Exception:
                            # The optional sidecar must not replace the gate's verdict.
                            print("staging rollout readiness mismatch evidence could not be written")
                    raise
                if ready:
                    health, health_headers, _ = client.request(url + "/health")
                    client.observation = f"{observed}readyz=200 health={health}"
                    if stale:
                        client.observation += f" application_image=stale polls={image_stale}"
                    if health == 200 and health_headers.get("x-two-worker-version") == version:
                        # Re-read control plane after the runtime probes; neither
                        # Worker activation nor container rollout is transactional.
                        deadline_aware_read(
                            client, lambda: active_worker(client, version), app, row, image,
                            drift_candidate, verification_started)
                        final = deadline_aware_read(
                            client, lambda: client.api(f"/containers/applications/{app['id']}/rollouts/{pinned['id']}"),
                            app, row, image, drift_candidate, verification_started)
                        require(mapping(final).get("id") == pinned["id"], "rollout_identity_drift")
                        # The instance counters can wobble between the `converged`
                        # and lag shapes while the exact build keeps serving, so
                        # either completed shape passes the re-read; identity,
                        # steps and failed/starting/scheduling stay exact.
                        final_complete = converged(final, image, pinned["target_version"])
                        if not final_complete and not active_lag(final, image, pinned["target_version"]):
                            shape = _rollout_shape(final, image, pinned["target_version"])
                            counts, progress_ok = shape if shape else ({}, False)
                            # A stop deliberately drops the singleton. Retry only
                            # its zero/starting shapes; never accept them as ready.
                            require(progress_ok and counts["healthy"] == counts["failed"] == 0
                                    and counts["active"] <= 1
                                    and counts["starting"] + counts["scheduling"] <= 1,
                                    "rollout_not_converged")
                            row = final
                            client.observation = rollout_observation(row)
                            if stale:
                                client.observation += f" application_image=stale polls={image_stale}"
                                if image_stale > APPLICATION_IMAGE_STALE_POLLS:
                                    raise GateError("application_image_drift", image_drift_detail(client, app, row, image))
                            lag_streak = 0
                            time.sleep(max(0, min(5, client.deadline - time.monotonic())))
                            continue
                        if stopped_this_poll and not final_complete:
                            # The pre-stop counters cannot skip lag confirmation.
                            complete, lag = False, True
                        final_app = deadline_aware_read(
                            client, lambda: application(client), app, final, image,
                            drift_candidate, verification_started)
                        require(final_app["id"] == app["id"]
                                and final_app["durable_objects"]["namespace_id"] == baseline["namespace_id"],
                                "application_identity_drift")
                        final_image = mapping(final_app.get("configuration")).get("image")
                        listing_seen_target = listing_seen_target or final_image == image
                        final_previous_image = mapping(final.get("current_configuration")).get("image")
                        verified_previous_image = (
                            isinstance(final_image, str) and re.fullmatch(IMAGE, final_image)
                            and isinstance(final_previous_image, str)
                            and re.fullmatch(IMAGE, final_previous_image)
                            and final_image == final_previous_image
                        )
                        later_rollouts = []
                        if final_image != image and verified_previous_image and not listing_seen_target:
                            final_rollouts = deadline_aware_read(
                                client, lambda: rollouts(client, app["id"]), final_app, final, image,
                                True, verification_started)
                            later_rollouts = [mapping(item) for item in final_rollouts
                                              if mapping(item).get("id") != pinned["id"]
                                              and timestamp(mapping(item).get("created_at"))
                                              > timestamp(pinned.get("created_at"))]
                        if (final_image != image and (not verified_previous_image or listing_seen_target
                                                      or later_rollouts)):
                            raise GateError("application_image_drift",
                                            image_drift_detail(client, final_app, final, image))
                        listing_lag = final_image != image
                        if complete or lag_streak + 1 >= ACTIVE_LAG_CONFIRMATIONS:
                            deadline_aware_read(
                                client, lambda: require(time.monotonic() < client.deadline, "rollout_timeout"),
                                final_app, final, image, listing_lag, verification_started)
                            evidence = {"verification_elapsed_seconds": round(time.monotonic() - verification_started, 3),
                                        "worker_version": version, "application_id": app["id"],
                                        "rollout_id": pinned["id"],
                                        "target_version": pinned["target_version"],
                                        "image": image, "revision": baseline["revision"],
                                        "build_id": baseline["build_id"],
                                        "deploy_id": baseline["deploy_id"],
                                        "readyz": 200, "health": 200}
                            if listing_lag:
                                evidence["application_listing_lag"] = True
                            if lag:
                                evidence["active_lag"] = True
                            save(args.evidence, evidence)
                            print("intended staging rollout completed; exact Worker and image ready")
                            return
                        lag_streak += 1
                        passed = True
        # Warming is allowed, but never acceptance evidence; discard the body.
        deadline_aware_read(
            client, lambda: client.request(url + "/health"), app, row, image, drift_candidate,
            verification_started)
        # Only once this build's rollout exists: before that nothing of ours runs.
        if pinned is not None and not probed:
            readiness = deadline_aware_read(
                client, lambda: unconverged_readiness(
                    client, url, version, baseline["revision"], baseline["build_id"],
                    baseline["deploy_id"], completed_zero_instance_rollout(row)),
                app, row, image, drift_candidate, verification_started)
            if readiness:
                failure, diagnostic = readiness
                if diagnostic:
                    client.observation += " " + diagnostic
                    if completed_zero_instance_rollout(row):
                        client.zero_instance_polls += 1
                        if client.zero_instance_first is None:
                            client.zero_instance_first = diagnostic
                        client.zero_instance_last = diagnostic
                if failure and "gateway_failure=" not in client.observation:
                    client.observation += " gateway_failure=" + failure
        if (stale and not passed and image_stale > APPLICATION_IMAGE_STALE_POLLS
                and "gateway_failure=" not in (client.observation or "")):
            raise GateError("application_image_drift", image_drift_detail(client, app, row, image))
        if not passed:
            lag_streak = 0
        time.sleep(max(0, min(5, client.deadline - time.monotonic())))
    # The deadline ran out while the listing still trailed a completed rollout:
    # that is the drift, not a bare timeout, so report it with its diagnostic.
    # A gateway failure named in the last observation keeps `rollout_timeout`,
    # because the rollback triggers key on that class plus the named failure.
    if image_stale and "gateway_failure=" not in (client.observation or ""):
        client.deadline = time.monotonic() + IMAGE_DRIFT_DIAGNOSTIC_SECONDS
        raise GateError("application_image_drift", image_drift_detail(client, app, row, image))
    record_zero_instance_timeout(client, row, verification_started)
    raise GateError("rollout_timeout")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["prepare", "receipt", "verify"])
    parser.add_argument("--receipt", required=True)
    parser.add_argument("--output", required=True)
    parser.add_argument("--config", default="wrangler.toml")
    parser.add_argument("--deploy-config", default="staging-deploy.json")
    parser.add_argument("--image-context", help="prepared local CI image stamp context")
    parser.add_argument("--evidence", default="staging-rollout-evidence.json")
    parser.add_argument("--verify-timeout-seconds", type=int, default=VERIFY_TIMEOUT_SECONDS,
                        help="verify deadline in seconds (1–600; default: 600)")
    parser.add_argument("--inject-gateway-failure", action="store_true",
                        help="prepare only: staging rollback drill — the generated "
                             "staging deploy config reports gateway not-ready")
    parser.add_argument("--inject-voice-stall", action="store_true",
                        help="prepare only: staging remediation drill — the generated "
                             "staging deploy config holds a stale creator map")
    parser.add_argument("--inject-unpaired-disconnect", action="store_true",
                        help="prepare only: staging remediation drill — the generated "
                             "staging deploy config holds an unpaired disconnect")
    args = parser.parse_args()
    if not 1 <= args.verify_timeout_seconds <= VERIFY_TIMEOUT_SECONDS:
        parser.error("--verify-timeout-seconds must be between 1 and 600")
    if args.inject_gateway_failure and args.mode != "prepare":
        parser.error("--inject-gateway-failure is prepare-only")
    if args.inject_voice_stall and args.mode != "prepare":
        parser.error("--inject-voice-stall is prepare-only")
    if args.inject_unpaired_disconnect and args.mode != "prepare":
        parser.error("--inject-unpaired-disconnect is prepare-only")
    client = None
    try:
        deadline = time.monotonic() + args.verify_timeout_seconds if args.mode == "verify" else None
        # `receipt` only reads the local Wrangler NDJSON; it needs no Cloudflare credentials.
        client = None if args.mode == "receipt" else Client(
            os.environ.get("CLOUDFLARE_ACCOUNT_ID"), os.environ.get("CLOUDFLARE_API_TOKEN"), deadline)
        {"prepare": prepare, "receipt": receipt, "verify": verify}[args.mode](args, client)
    except GateError as error:
        print(f"staging rollout gate failed: {error}")
        if error.detail:
            print(f"staging rollout diagnostic: {error.detail}")
        if client is not None and client.observation:
            print(f"last observation before {'timeout' if str(error) == 'rollout_timeout' else 'failure'}: "
                  f"{client.observation}")
        return 1
    except Exception:
        # No traceback: filesystem, SDK receipt and JSON errors may carry data.
        print("staging rollout gate failed: invalid_local_receipt")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
