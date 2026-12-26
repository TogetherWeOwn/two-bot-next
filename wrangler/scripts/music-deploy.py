#!/usr/bin/env python3
"""Fail-closed Cloudflare checks for deploy-music-production.yml.

Every check reads the deployment Cloudflare is actually serving, never a
local claim:

  live      the environment serves exactly one version, at 100%, tagged SHA
            (with --run, uploaded with that message; with --pool, serving that
            MUSIC_POOL_SIZE or the committed one; with --version, exactly that
            Cloudflare version, because two uploads can share a SHA)
  promote   one staging snapshot: staging serves SHA, uploaded by a successful
            staging run of the workflow on main (the staging-first rule), and a
            committed production pool above zero needs that staging pool at
            zero with no staging player still running (the three Discord apps
            are shared)
  drain     set the pool of the one approved, served production version to 0
            through Cloudflare's settings, so no code, image or config ships,
            and read back that nothing else changed; refused once the approval
            has expired, checked right before that one write
  qualify   deploy-music-staging may arm staging: Cloudflare answers a
            structured 404/10007 for two-music-production (never uploaded), and
            main commits production pool 0; with --production-holds N, production
            may be live but must serve (and main commit) a pool of at most N, so
            staging arms only the identities above it. Every token in
            STAGING_APP_TOKENS (comma-separated: all that the run starts or seats)
            must belong to its own Discord app, none of them production's
  deploy-followups  upload and verify the private Discord delivery Worker
  catalogue    compare intended, account and published search fingerprints
  needed    deploy-music-auto: does staging still lack a main commit's Music inputs
  baseline  print the action, commit and version production serves, read from
            Cloudflare with the read-only probe token and proven by its run
  forward   a release run: refuse a SHA older than production, or any after a drain

Run from wrangler/ with Cloudflare credentials in the environment.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import hmac
import json
import os
import re
import secrets
import struct
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timedelta, timezone
from http.client import HTTPException, IncompleteRead
from pathlib import Path

CONFIG = "music.wrangler.toml"
FOLLOWUPS_CONFIG = "music-followups.wrangler.toml"
WORKFLOW = ".github/workflows/deploy-music-production.yml"
POOL = "MUSIC_POOL_SIZE"
RUN_MESSAGE = re.compile(r"music (staging|production|drain) run ([1-9][0-9]{0,19})")
PRODUCTION_SCRIPT = "/workers/scripts/two-music-production"
NAMESPACE_ID = re.compile(r"[0-9a-f]{32}")
OBJECT_ID = re.compile(r"[0-9a-f]{64}")
UUID_ID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
DISCORD_ID = re.compile(r"[1-9][0-9]{16,19}")
CATALOGUE_ROUTE = "/release/catalogue"
MAX_CATALOGUE_IDS = 1_000_000
RELEASE_INPUTS = (
    "wrangler/src/music/", "wrangler/src/request-id.ts", "wrangler/src/worker-request-id.ts",
    "wrangler/src/security-headers.ts", "wrangler/src/stream-read.ts", "wrangler/src/music-bridge.ts",
    "wrangler/music.wrangler.toml", "wrangler/music-followups.wrangler.toml",
    "wrangler/package.json", "wrangler/package-lock.json",
    "crates/music-worker/", "crates/music-core/", "crates/music-nntune/", "crates/music-worker-dave/",
    "crates/music-audio/", "crates/core/", "crates/voice-probe/",
    "Cargo.toml", "Cargo.lock", "rust-toolchain.toml",
)
# Tests do not reach the image, except music-audio's: the worker embeds its test tone.
RELEASE_TESTS = tuple(f":(exclude){item}tests/" for item in RELEASE_INPUTS
                      if item.startswith("crates/") and item != "crates/music-audio/")
STAGING_TITLE = re.compile(r"music (release|staging) ([0-9a-f]{40})")
# A staging player that never started has no VM to stop: its record reads inactive
# with no start time and no location, and the staging rollout that follows every
# qualification run leaves exactly that.
INACTIVE_SETTLED = timedelta(minutes=10)
# Every state Cloudflare documents for a container instance.
INSTANCE_STATES = ("provisioning", "running", "failed", "stopping", "stopped", "unhealthy", "inactive", "unknown")


class Refused(Exception):
    pass


class NotFound(Refused):
    """Cloudflare answered 404. For a player that is a missing record, so require_none_running has to decide."""


class Settling(Refused):
    """The one refusal that only time cures: an exit record younger than INACTIVE_SETTLED."""

    def __init__(self, message: str, ready_at: datetime):
        super().__init__(message)
        self.ready_at = ready_at


def single_version(status: dict) -> str:
    """The only version a deployment serves; refuses splits and partial rollouts."""
    versions = status.get("versions")
    if not isinstance(versions, list) or len(versions) != 1:
        raise Refused("the deployment must serve exactly one version")
    version = versions[0]
    if not isinstance(version, dict) or version.get("percentage") != 100 or not isinstance(version.get("version_id"), str):
        raise Refused("the deployment must serve one version at 100%")
    return version["version_id"]


def require_tag(version: dict, sha: str) -> str:
    """The version's message, once its tag proves it was built from `sha`."""
    annotations = version.get("annotations") or {}
    if annotations.get("workers/tag") != sha:
        raise Refused(f"the live version is not tagged {sha}")
    return str(annotations.get("workers/message") or "")


def uploader(message: str, actions: set[str]) -> tuple[str, str]:
    """The (action, run ID) a version's message names, if `actions` allows it."""
    match = RUN_MESSAGE.fullmatch(message)
    if not match or match.group(1) not in actions:
        raise Refused(f"the live version was not uploaded by a {'/'.join(sorted(actions))} run of this workflow")
    return match.group(1), match.group(2)


def require_run(run: dict, action: str, run_id: str, sha: str, repo: str, current: bool = False) -> None:
    """The uploading run: this workflow, from main, the named action on `sha`, finished.

    Staging qualification needs success. A production or drain upload passed
    every pre-upload gate, so a later failure or cancellation must not block a drain.
    A `release` run uploads both; `current` is that run promoting its own staging
    upload, so it is still in progress.
    """
    finished = ("success",) if action == "staging" else ("success", "failure", "cancelled", "timed_out")
    titles = {f"music release {sha}"} if action != "drain" else set()
    if not current:
        titles.add(f"music {action} {sha}")
    done = current or (run.get("status") == "completed" and run.get("conclusion") in finished)
    if (str(run.get("id")) != run_id or run.get("path", "").split("@")[0] != WORKFLOW
            or run.get("event") != "workflow_dispatch" or run.get("head_branch") != "main"
            or (run.get("repository") or {}).get("full_name") != repo
            or (run.get("head_repository") or {}).get("full_name") != repo
            or run.get("display_title") not in titles
            or run.get("run_attempt") != 1 or not done):
        raise Refused(f"run {run_id} attempt 1 is not a finished {action} deploy of {sha} from main")


def live_pool(version: dict) -> int | None:
    """The served pool size: absent is an empty pool; a secret or bad value is unknown."""
    bindings = version_bindings(version)
    if bindings is None:
        return None
    found = [b for b in bindings if b.get("name") == POOL]
    if not found:
        return 0
    text = found[0].get("text")
    if len(found) != 1 or found[0].get("type") != "plain_text" or not isinstance(text, str):
        return None
    return int(text) if re.fullmatch(r"[0-3]", text) else None


def version_bindings(version: dict) -> list[dict] | None:
    resources = version.get("resources")
    bindings = resources.get("bindings") if isinstance(resources, dict) else None
    return bindings if isinstance(bindings, list) and all(isinstance(b, dict) for b in bindings) else None


def committed_pool(config: dict, env: str) -> int:
    text = config.get("env", {}).get(env, {}).get("vars", {}).get(POOL, "")
    return int(text) if re.fullmatch(r"[0-3]", text) else 0


def require_handoff(production_pool: int, staging_version: dict | None) -> None:
    if production_pool == 0:
        return
    if staging_version is None or live_pool(staging_version) != 0:
        raise Refused("staging still holds the shared music apps; drain it to MUSIC_POOL_SIZE 0 first")
    version_id = staging_version.get("id")
    if not isinstance(version_id, str) or not UUID_ID.fullmatch(version_id):
        raise Refused("the serving staging version ID is missing")
    namespace = staging_player_namespace(staging_version)
    application = staging_player_application(namespace)
    verify_player_exits_once_settled(namespace, application)
    if served("staging").get("id") != version_id:
        raise Refused("the serving staging version changed during player exit verification")


def wrangler(env: str, *args: str, config: str = CONFIG) -> dict:
    command = ["npx", "--no-install", "wrangler", *args, "--config", config, "--env", env, "--json"]
    try:
        out = subprocess.run(command, check=True, capture_output=True, text=True).stdout
        return json.loads(out[out.index("{"):out.rindex("}") + 1])
    except (subprocess.CalledProcessError, ValueError) as error:
        raise Refused(f"could not read the {env} music Worker from Cloudflare") from error


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """A redirect would carry the bearer token elsewhere; it surfaces as an HTTPError instead."""

    def redirect_request(self, *args, **kwargs):
        return None


def _open(request: urllib.request.Request):
    return urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect).open(request, timeout=30)


@contextlib.contextmanager
def _response(request: urllib.request.Request):
    """The answer to `request`, closed on leaving. An HTTPError is an open response too, and Python
    can print the provider's text when it has to clean one up."""
    try:
        with _open(request) as response:
            yield response
    except urllib.error.HTTPError as error:
        error.close()
        raise


def whole_body(response) -> bytes:
    """The body of a reply that says once where it ends and arrived up to there.

    http.client is more lenient. It returns a body that is shorter than declared, or chunks without their ending."""
    headers = response.headers
    # It also ignores a header that follows a broken line or is folded into the header above it.
    hidden = headers.defects or headers.get_payload() or re.search(r"[\r\n]", "".join(headers.values()))
    lengths = headers.get_all("Content-Length", [])
    codings = [coding.lower() for coding in headers.get_all("Transfer-Encoding", [])]
    if hidden or codings != ([] if lengths else ["chunked"]):
        raise IncompleteRead(b"")
    if lengths:
        body = response.read(65536)
        if lengths != [str(len(body))]:
            raise IncompleteRead(body)
        return body
    body = b""
    while True:
        # A chunk is its size in hex, a line end, that many bytes and a line end. The last one has size 0.
        size = re.fullmatch(rb"([0-9a-fA-F]{1,5})\r\n", response.fp.readline(7))
        part = response.fp.read(int(size[1], 16)) if size else b""
        body += part
        if not size or response.fp.read(2) != b"\r\n" or len(body) > 65536:
            raise IncompleteRead(body)
        if not part:
            return body


def unique(pairs: list[tuple[str, object]]) -> dict:
    """A JSON object that names every key once. json.loads alone would keep only the last value of a repeated key."""
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate key")
    return result


def complete_json(response, status: int = 200) -> object:
    """The JSON of a reply that proves something about production or a Discord app. Anything partial or ambiguous raises."""
    if response.status != status:
        raise ValueError("unexpected status")
    return json.loads(whole_body(response), object_pairs_hook=unique)


def catalogue_request(origin: str, key: bytes, after: int) -> urllib.request.Request:
    body = str(after).encode("ascii")
    stamp = int(time.time())
    nonce = secrets.token_bytes(16)
    target = origin + CATALOGUE_ROUTE
    message = b"two-music-control-v1\x03"
    for field in (b"POST", target.encode("ascii")):
        message += struct.pack(">Q", len(field)) + field
    message += hashlib.sha256(body).digest() + struct.pack(">Q", stamp) + nonce
    return urllib.request.Request(target, data=body, method="POST", headers={
        "x-music-timestamp": str(stamp), "x-music-nonce": nonce.hex(),
        "x-music-signature": hmac.digest(key, message, "sha256").hex(),
    })


def catalogue_receipt(raw: bytes) -> dict:
    try:
        evidence = json.loads(raw.decode("utf-8"), object_pairs_hook=unique)
        if len(raw) > 1024 or not isinstance(evidence, dict) or set(evidence) != {"account", "search"}:
            raise ValueError("unexpected evidence")
        for value in evidence.values():
            if (not isinstance(value, dict) or set(value) != {"count", "sha256"}
                    or type(value["count"]) is not int or not 0 <= value["count"] <= MAX_CATALOGUE_IDS
                    or not isinstance(value["sha256"], str)
                    or not re.fullmatch(r"[a-f0-9]{64}", value["sha256"])):
                raise ValueError("invalid fingerprint")
    except (ValueError, RecursionError):
        raise Refused("malformed catalogue evidence") from None
    return evidence


def verify_catalogue(env: str, sha: str, repo: str) -> None:
    expected = os.environ.get("EXPECTED_CATALOGUE", "")
    match = re.fullmatch(r"([1-9][0-9]{0,6}):([a-f0-9]{64})", expected)
    if not match or int(match[1]) > MAX_CATALOGUE_IDS:
        raise Refused("expected catalogue must be a positive count and lowercase SHA-256 digest")
    intended = {"count": int(match[1]), "sha256": match[2]}
    origin = os.environ.get("MUSIC_CATALOGUE_ORIGIN", "")
    key = os.environ.get("MUSIC_CATALOGUE_HMAC", "")
    if (len(origin) > 261 or not re.fullmatch(r"https://[a-z0-9-]+(?:\.[a-z0-9-]+)+", origin)
            or not re.fullmatch(r"[a-f0-9]{64}", key)):
        raise Refused("catalogue HTTPS origin and release key are required")
    signing_key = bytes.fromhex(key)
    version = served(env)
    version_id = version.get("id")
    if not isinstance(version_id, str) or not re.fullmatch(r"[a-f0-9-]{36}", version_id):
        raise Refused("the serving music Worker version is unknown")
    proven(version, {"staging"} if env == "staging" else {"production", "drain"}, sha, repo)

    after = int(time.time() * 1000)
    deadline = time.monotonic() + 590
    while time.monotonic() < deadline:
        try:
            request = catalogue_request(origin, signing_key, after)
            with _response(request) as response:
                if response.status == 200 and response.headers.get("x-music-version-id") == version_id:
                    raw = response.read(1025)
                    nonce = request.get_header("X-music-nonce")
                    message = f"two-music-catalogue-receipt-v1\n{nonce}\n{version_id}\n".encode("ascii") + raw
                    mac = response.headers.get("x-music-receipt-mac", "")
                    if not re.fullmatch(r"[a-f0-9]{64}", mac) or not hmac.compare_digest(
                            mac, hmac.digest(signing_key, message, "sha256").hex()):
                        raise Refused("catalogue receipt authentication failed")
                    evidence = catalogue_receipt(raw)
                    break
                if response.status != 202:
                    raise Refused("catalogue probe could not verify the serving Worker")
        except (OSError, ValueError, HTTPException):
            raise Refused("catalogue probe failed") from None
        time.sleep(3)
    else:
        raise Refused("no fresh complete catalogue snapshot before the deadline")
    if time.monotonic() >= deadline or served(env).get("id") != version_id:
        raise Refused("catalogue evidence expired or the serving Worker changed")
    evidence["intended"] = intended
    report = json.dumps(evidence, sort_keys=True)
    print(report)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with Path(summary).open("a") as out:
            out.write(f"```json\n{report}\n```\n")
    if evidence["account"] != intended or evidence["search"] != intended:
        raise Refused("catalogue counts or digests differ")


def cloudflare_request(path: str, token_variable: str = "CLOUDFLARE_API_TOKEN") -> urllib.request.Request:
    account = os.environ.get("CLOUDFLARE_ACCOUNT_ID", "")
    token = os.environ.get(token_variable, "")
    # A malformed token could echo into a header error.
    if not re.fullmatch(r"[0-9a-f]{32}", account) or not re.fullmatch(r"[A-Za-z0-9_-]{20,200}", token):
        raise Refused("Cloudflare account and token are required for deployment readback")
    return urllib.request.Request(f"https://api.cloudflare.com/client/v4/accounts/{account}{path}",
                                  headers={"Authorization": f"Bearer {token}", "Cache-Control": "no-cache"})


# The staging deploy token is scoped to the staging Workers only (#3051), so
# it cannot read the production scripts.
PRODUCTION_PROBE_TOKEN = "PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN"


def settings_request(name: str) -> urllib.request.Request:
    return cloudflare_request(f"/workers/scripts/{name}/settings", PRODUCTION_PROBE_TOKEN)


def cloudflare_evidence(path: str) -> dict:
    limit = 2 << 20
    unavailable = "Cloudflare staging player readback is unavailable"
    malformed = "Cloudflare staging player readback is malformed"
    try:
        with _open(cloudflare_request(path)) as response:
            body = response.read(limit + 1)
            if response.status != 200 or len(body) > limit:
                raise Refused(malformed)
        evidence = json.loads(body)
    except urllib.error.HTTPError as error:
        error.close()
        raise (NotFound if error.code == 404 else Refused)(f"{unavailable} (HTTP {error.code})") from None
    except (OSError, HTTPException):
        raise Refused(f"{unavailable} (no answer)") from None
    except (ValueError, RecursionError):
        raise Refused(malformed) from None
    # The Durable Object roster can omit errors or return null on success.
    if not isinstance(evidence, dict) or evidence.get("success") is not True or evidence.get("errors") not in (None, []):
        raise Refused(malformed)
    return evidence


def evidence_rows(evidence: dict) -> list[dict]:
    rows = evidence.get("result")
    if not isinstance(rows, list) or not all(isinstance(row, dict) for row in rows):
        raise Refused("Cloudflare staging player inventory is malformed")
    return rows


def inventory(path: str, next_key: str, query_key: str, size_key: str = "per_page") -> list[dict]:
    page_size = 100
    rows = []
    query = {size_key: page_size}
    seen = set()
    for _ in range(8):
        evidence = cloudflare_evidence(f"{path}?{urllib.parse.urlencode(query)}")
        page = evidence_rows(evidence)
        info = evidence.get("result_info")
        if not isinstance(info, dict) or len(page) > page_size:
            break
        if query_key == "page_token" and (info.get("page_token") or None) != query.get(query_key):
            break
        rows.extend(page)
        cursor = info.get(next_key)
        if cursor is None or cursor == "":
            return rows
        if not isinstance(cursor, str) or len(cursor) > 1024 or cursor in seen:
            break
        seen.add(cursor)
        query[query_key] = cursor
    raise Refused("Cloudflare staging player inventory is incomplete")


def staging_player_namespace(version: dict) -> str:
    matches = [b for b in version_bindings(version) or [] if b.get("name") == "MUSIC_BOT"]
    if len(matches) == 1:
        binding = matches[0]
        namespace = binding.get("namespace_id")
        if (binding.get("type") == "durable_object_namespace" and binding.get("class_name") == "MusicBot"
                and binding.get("script_name") in (None, "two-music-staging")
                and binding.get("environment") in (None, "staging")
                and isinstance(namespace, str) and NAMESPACE_ID.fullmatch(namespace)):
            return namespace
    raise Refused("the serving staging version has no unambiguous MusicBot namespace")


def staging_player_application(namespace: str) -> str:
    apps = inventory("/containers/applications", "next_page_token", "page_token")
    matches = [a for a in apps if isinstance(a.get("durable_objects"), dict)
               and a["durable_objects"].get("namespace_id") == namespace]
    if len(matches) == 1:
        application = matches[0].get("id")
        if isinstance(application, str) and UUID_ID.fullmatch(application):
            return application
    raise Refused("the staging MusicBot container application is missing or ambiguous")


def evidence_time(value: object) -> datetime:
    if isinstance(value, str) and len(value) <= 40:
        try:
            parsed = datetime.fromisoformat(value)
            if parsed.utcoffset() == timedelta(0):
                return parsed
        except ValueError:
            pass
    raise Refused("Cloudflare staging player evidence has an invalid timestamp")


def record_summary(row: dict) -> str:
    """Why a record is refused. CI logs are public, so this never repeats a value Cloudflare sent."""
    status = row.get("status")
    status = status if isinstance(status, dict) else {}
    state = status.get("state")
    try:
        age = f"{(datetime.now(timezone.utc) - evidence_time(status.get('updated_at'))).total_seconds():.0f}s ago"
    except Refused:
        age = "at an unknown time"
    return (f"state {state if state in INSTANCE_STATES else 'unrecognized'}, "
            f"{'not started' if row.get('started_at') is None else 'started'}, "
            f"{'not placed' if row.get('location') is None else 'placed'}, updated {age}")


def terminal_record(row: object, actor: str, application: str) -> tuple[str, datetime]:
    if not isinstance(row, dict) or row.get("id") != actor or row.get("application_id") != application:
        raise Refused("Cloudflare's answer for a staging music player is not that player's record")
    refusal = f"a staging music player is active or lacks current exit evidence ({record_summary(row)})"
    status = row.get("status")
    state = status.get("state") if isinstance(status, dict) else None
    if state in ("stopped", "inactive"):
        updated = evidence_time(status.get("updated_at"))
        started = row.get("started_at")
        now = datetime.now(timezone.utc)
        if updated <= now:
            if state == "stopped" and (started is None or evidence_time(started) <= updated):
                return state, updated
            if state == "inactive" and started is None and row.get("location") is None:
                if now - updated > INACTIVE_SETTLED:
                    return state, updated
                raise Settling(refusal, updated + INACTIVE_SETTLED)
    raise Refused(refusal)


def verify_player_exits_once_settled(namespace: str, application: str, attempts: int = 3) -> None:
    known: set[str] = set()
    for attempt in range(attempts):
        try:
            return verify_player_exits(namespace, application, known)
        except Settling as settling:
            wait = (settling.ready_at - datetime.now(timezone.utc)).total_seconds()
            if attempt == attempts - 1 or wait > INACTIVE_SETTLED.total_seconds():
                raise
            print(f"a staging player record settles in {max(wait, 0):.0f}s; waiting")
            time.sleep(max(wait, 0) + 1)


def require_none_running(application: str) -> None:
    """Cloudflare removes the record of a stopped player after a while. Its count of running players still answers then.

    `active` plus `assigned` is Cloudflare's own definition of the running players. The other counts include idle spares."""
    result = cloudflare_evidence(f"/containers/applications/{application}").get("result")
    health = result.get("health") if isinstance(result, dict) and result.get("id") == application else None
    counts = health.get("instances") if isinstance(health, dict) else None
    running = [counts.get(state) for state in ("active", "assigned")] if isinstance(counts, dict) else [None]
    if any(type(count) is not int or count < 0 for count in running):
        raise Refused("Cloudflare's count of running staging music players is malformed")
    if sum(running):
        raise Refused(f"Cloudflare counts {sum(running)} running staging music players, and at least one has no instance record")


def verify_player_exits(namespace: str, application: str, known: set[str] | None = None) -> None:
    """Require that every player Cloudflare stores or lists, and every player already in `known`, has stopped.

    A player with a record must show its exit. One without a record passes only while Cloudflare counts no running player.

    New players join `known`, so none is forgotten when it leaves Cloudflare's lists while the caller waits for another one."""
    known = set() if known is None else known
    present = set()
    objects = inventory(f"/workers/durable_objects/namespaces/{namespace}/objects", "cursor", "cursor", "limit")
    seen = set()
    for obj in objects:
        actor = obj.get("id")
        stored = obj.get("hasStoredData")
        if not isinstance(actor, str) or not OBJECT_ID.fullmatch(actor) or actor in seen or type(stored) is not bool:
            raise Refused("Cloudflare staging MusicBot namespace inventory is malformed")
        seen.add(actor)
        if stored:
            present.add(actor)

    path = f"/containers/applications/{application}"
    listed = {}
    for row in inventory(f"{path}/instances-v2", "next_page_token", "page_token"):
        actor = row.get("id")
        if not isinstance(actor, str) or not OBJECT_ID.fullmatch(actor) or actor in listed:
            raise Refused("Cloudflare staging player instance inventory is malformed")
        listed[actor] = row
    present.update(listed)
    known.update(present)
    missing, wait = False, None
    try:
        exits = {actor: terminal_record(row, actor, application) for actor, row in listed.items()}
    except Settling as settling:
        wait = settling
    for actor in sorted(known):
        try:
            current = terminal_record(cloudflare_evidence(f"{path}/instances/{actor}").get("result"), actor, application)
        except NotFound:
            missing = True
            continue
        except Settling as settling:
            # A wait cannot put this player back in Cloudflare's lists.
            if not wait and actor not in present:
                raise Refused(str(settling)) from None
            wait = wait or settling
        except Refused:
            if not wait:
                raise
        # Every player is read again after the wait. Until then only a missing record matters.
        if wait:
            continue
        previous = exits.get(actor)
        if (current[0] == "inactive" or (previous and previous[0] == "inactive")) and current != previous:
            raise Refused("the reviewed inactive staging player record needs matching list and direct evidence")
        if previous and current[1] < previous[1]:
            raise Refused("Cloudflare returned stale staging player exit evidence")
    if missing or not present:
        require_none_running(application)
    if wait:
        raise wait


def is_discord_id(value: object) -> bool:
    """Whether this is 17 to 20 digits, as Discord writes an ID, that fit in its unsigned 64 bits."""
    return isinstance(value, str) and DISCORD_ID.fullmatch(value) is not None and int(value) < 2 ** 64


def script_settings(response) -> dict:
    """A Worker's settings, shaped like a version, if the whole answer says that Cloudflare served them; otherwise empty."""
    payload = complete_json(response)
    succeeded = isinstance(payload, dict) and payload.get("success") is True and payload.get("errors") in (None, [])
    return {"resources": payload.get("result")} if succeeded else {}


def production_absent() -> bool:
    """True only on Cloudflare's structured 404/10007 for the production music Worker script, from the account that serves production.

    False if Cloudflare serves the script. A 404 that contradicts itself is neither, so it raises."""
    try:
        with _response(settings_request("two-bot-next-production")) as response:
            if not version_bindings(script_settings(response)):
                raise ValueError("no settings")
    except (OSError, ValueError, RecursionError, HTTPException) as error:
        raise Refused("the Cloudflare account does not serve two-bot-next-production") from error
    try:
        with _open(settings_request("two-music-production")):
            return False
    except urllib.error.HTTPError as error:
        with error:
            if error.code != 404:
                raise Refused(f"Cloudflare answered {error.code} for the production music Worker") from error
            try:
                answer = complete_json(error.fp, 404)
            except (OSError, HTTPException) as lost:
                raise Refused("Cloudflare's 404 for the production music Worker did not arrive in full") from lost
            except (ValueError, RecursionError) as bad:
                raise Refused("Cloudflare's 404 carried no structured error") from bad
        match answer:
            # int() keeps out 10007.0, which Python takes as equal to 10007.
            case {"success": False, "errors": [{"code": int(code)}]} if code == 10007 and answer.get("result") is None:
                return True
        raise Refused("Cloudflare's 404 does not prove that the production music Worker was never uploaded")
    except (OSError, HTTPException) as error:
        raise Refused("could not reach Cloudflare to prove production absent") from error


def production_version() -> dict:
    """The bindings the production music Worker serves, from its read-only script settings; empty if they are not a music Worker's."""
    try:
        with _response(settings_request("two-music-production")) as response:
            version = script_settings(response)
    except (OSError, ValueError, RecursionError, HTTPException) as error:
        raise Refused("could not read the production music pool") from error
    return version if any(b.get("name") == "MUSIC_BOT" for b in version_bindings(version) or []) else {}


def production_apps(holds: int) -> tuple[int, list[str]] | None:
    """The pool production serves and the Discord app of every slot it may hold; None if it was never uploaded."""
    if production_absent():
        return None
    version = production_version() if holds else {}
    pool = live_pool(version)
    if pool is None or pool > holds:
        raise Refused("two-music-production exists, so it may hold the shared music apps")
    apps = []
    # A drained slot still counts: its player can be stopping, and the next release arms it again.
    for slot in range(1, holds + 1):
        found = [b for b in version_bindings(version) or [] if b.get("name") == f"MUSIC_BOT_APP_{slot}"]
        app = found[0].get("text") if len(found) == 1 and found[0].get("type") == "plain_text" else None
        if not is_discord_id(app):
            raise Refused(f"production does not serve one readable Discord app ID for music slot {slot}")
        apps.append(app)
    return pool, apps


def discord_app(token: str) -> str:
    """The Discord app that `token` logs in as, as Discord reports it."""
    # A malformed token could echo into a header error.
    if not re.fullmatch(r"[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+){2}", token):
        raise Refused("a staging music token is missing or disarmed, so its Discord app is unknown")
    request = urllib.request.Request("https://discord.com/api/v10/applications/@me", headers={
        "Authorization": f"Bot {token}", "User-Agent": "DiscordBot (https://github.com/TogetherWeOwn/two-bot-next, 1)"})
    try:
        with _response(request) as response:
            app = complete_json(response).get("id")
    except (OSError, ValueError, AttributeError, RecursionError, HTTPException):
        app = None
    if not is_discord_id(app):
        raise Refused("Discord did not say which app a staging music token belongs to")
    return app


def require_separate_apps(tokens: list[str], holds: int) -> None:
    production = production_apps(holds)
    apps = [discord_app(token) for token in tokens] + (production[1] if production else [])
    if len(set(apps)) != len(apps):
        raise Refused("a staging music token shares its Discord app with production or with another staging token")
    if production_apps(holds) != production:
        raise Refused("production changed while the Discord apps were compared")


def served(env: str, config: str = CONFIG) -> dict:
    version_id = single_version(wrangler(env, "deployments", "status", config=config))
    version = wrangler(env, "versions", "view", version_id, config=config)
    if version.get("id") != version_id:
        raise Refused(f"Cloudflare returned a different {env} music Worker version")
    return version


def require_disabled_observability(observability: object) -> None:
    # Cloudflare's script-settings endpoint returns an explicit null after
    # disabling observability. The general settings endpoint omits that field.
    if observability is None:
        return
    if not isinstance(observability, dict) or observability.get("enabled") is not False:
        raise Refused("Discord delivery observability must be disabled")
    for sink in ("logs", "traces"):
        if sink in observability:
            config = observability[sink]
            if not isinstance(config, dict) or config.get("enabled") is not False or config.get("destinations"):
                raise Refused(f"Discord delivery {sink} must be disabled")
            if sink == "logs" and config.get("invocation_logs") not in (False, None):
                raise Refused("Discord delivery invocation logs must be disabled")


def followups_settings(path: str) -> dict:
    try:
        with _response(cloudflare_request(path)) as response:
            body = response.read(65537)
            if len(body) > 65536:
                raise Refused("Discord delivery script settings exceed the readback limit")
            payload = json.loads(body)
    except (OSError, ValueError, RecursionError, HTTPException) as error:
        raise Refused("could not read Discord delivery script settings") from error
    if (not isinstance(payload, dict) or payload.get("success") is not True
            or payload.get("errors") not in (None, []) or not isinstance(payload.get("result"), dict)):
        raise Refused("could not verify Discord delivery script settings")
    settings = payload["result"]
    if (settings.get("logpush") is not False
            or settings.get("tail_consumers") not in (None, [])
            or settings.get("streaming_tail_consumers") not in (None, [])):
        raise Refused("Discord delivery telemetry exports must be disabled")
    return settings


def verify_followups(env: str, sha: str, message: str) -> None:
    live = served(env, FOLLOWUPS_CONFIG)
    if require_tag(live, sha) != message:
        raise Refused(f"{env} Discord delivery does not serve this run's upload")
    path = f"/workers/scripts/two-music-followups-{env}"
    script = followups_settings(path + "/script-settings")
    if "observability" not in script:
        raise Refused("Discord delivery observability readback is missing")
    require_disabled_observability(script["observability"])
    settings = followups_settings(path + "/settings")
    if "observability" in settings:
        require_disabled_observability(settings["observability"])
    print(f"{env} Discord delivery serves {live.get('id')} tagged {sha} with telemetry disabled")


def proven(version: dict, actions: set[str], sha: str, repo: str) -> dict:
    """The run that uploaded `version`, once GitHub confirms it."""
    action, run_id = uploader(require_tag(version, sha), actions)
    run = json.loads(subprocess.run(["gh", "api", f"repos/{repo}/actions/runs/{run_id}/attempts/1"],
                                    check=True, capture_output=True, text=True).stdout)
    require_run(run, action, run_id, sha, repo, current=run_id == os.environ.get("GITHUB_RUN_ID"))
    return run


def cloudflare_result(request: urllib.request.Request) -> dict:
    """The result of one Cloudflare call about the production music Worker. Anything partial or ambiguous is refused."""
    try:
        with _response(request) as response:
            payload = complete_json(response)
    except (OSError, ValueError, RecursionError, HTTPException) as error:
        why = f"HTTP {error.code}" if isinstance(error, urllib.error.HTTPError) else type(error).__name__
        raise Refused(f"Cloudflare gave no usable answer about the production music Worker ({why})") from None
    if (not isinstance(payload, dict) or payload.get("success") is not True or payload.get("errors") not in (None, [])
            or not isinstance(payload.get("result"), dict)):
        raise Refused("Cloudflare gave no usable answer about the production music Worker")
    return payload["result"]


def production_served(token_variable: str = "CLOUDFLARE_API_TOKEN") -> dict:
    """The version production serves, from Cloudflare's API alone, so it needs no Wrangler and no checkout of that version."""
    deployments = cloudflare_result(cloudflare_request(f"{PRODUCTION_SCRIPT}/deployments", token_variable)).get("deployments")
    # Cloudflare documents the first deployment as the one that serves traffic.
    if not isinstance(deployments, list) or not deployments or not isinstance(deployments[0], dict):
        raise Refused("production serves no known music Worker version")
    version_id = single_version(deployments[0])
    if not UUID_ID.fullmatch(version_id):
        raise Refused("the serving production music version ID is malformed")
    version = cloudflare_result(cloudflare_request(f"{PRODUCTION_SCRIPT}/versions/{version_id}", token_variable))
    if version.get("id") != version_id:
        raise Refused("Cloudflare returned a different production music Worker version")
    return version


def production_release(repo: str) -> dict:
    """What production serves now. A GitHub run's colour never decides it: a run can fail after its upload is live."""
    version = production_served(PRODUCTION_PROBE_TOKEN)
    sha = (version.get("annotations") or {}).get("workers/tag")
    if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise Refused("the serving production music version names no commit")
    run = proven(version, {"production", "drain"}, sha, repo)
    return {"action": run["display_title"].split(" ")[1], "sha": sha, "version": version["id"]}


def unchanged_by_drain(version: dict) -> dict:
    """Everything about a version that a drain must leave alone: its code, its bindings and its runtime."""
    resources = version.get("resources") or {}
    etag, runtime = (resources.get("script") or {}).get("etag"), resources.get("script_runtime") or {}
    bindings = version_bindings(version)
    if not isinstance(etag, str) or not etag or not bindings:
        raise Refused("Cloudflare did not say what code and bindings the production music version has")
    rest = {binding.get("name"): binding for binding in bindings if binding.get("name") != POOL}
    if len(rest) != sum(binding.get("name") != POOL for binding in bindings) or not all(isinstance(name, str) for name in rest):
        raise Refused("the production music version has an unnamed or repeated binding")
    return {"etag": etag, "bindings": rest, **{key: runtime.get(key) for key in ("compatibility_date", "compatibility_flags")}}


def drain_request(bindings: dict, sha: str, message: str) -> urllib.request.Request:
    """Cloudflare's settings patch. It takes no code: the new version keeps the latest one's, and inherits each named binding."""
    settings = {"bindings": [*({"type": "inherit", "name": name} for name in bindings),
                             {"type": "plain_text", "name": POOL, "text": "0"}],
                "annotations": {"workers/tag": sha, "workers/message": message}}
    boundary = secrets.token_hex(16)
    body = (f'--{boundary}\r\nContent-Disposition: form-data; name="settings"\r\nContent-Type: application/json\r\n\r\n'
            f"{json.dumps(settings)}\r\n--{boundary}--\r\n").encode()
    request = cloudflare_request(f"{PRODUCTION_SCRIPT}/settings")
    return urllib.request.Request(request.full_url, data=body, method="PATCH", headers={
        **dict(request.header_items()), "Content-Type": f"multipart/form-data; boundary={boundary}"})


def drain(sha: str, version_id: str, repo: str, message: str, expires: int) -> dict:
    """Stop Music on exactly the approved version: the same code and settings, with an empty pool."""
    live = production_served()
    if live["id"] != version_id:
        raise Refused(f"production serves version {live['id']}, not the approved {version_id}")
    proven(live, {"production", "drain"}, sha, repo)
    kept = unchanged_by_drain(live)
    uploaded = cloudflare_result(cloudflare_request(f"{PRODUCTION_SCRIPT}/versions?per_page=1")).get("items")
    # The patch starts from the latest upload, which need not be the served one.
    if not isinstance(uploaded, list) or not uploaded or not isinstance(uploaded[0], dict) or uploaded[0].get("id") != version_id:
        raise Refused("a newer music version was uploaded but is not served, so a drain would ship it")
    patch = drain_request(kept["bindings"], sha, message)
    # The reads above take time. This stays outside the try, which hands a patch without an answer to the readback.
    if time.time() >= expires:
        raise Refused("the approval expired before the drain could change anything")
    try:
        cloudflare_result(patch)
    except Refused as error:
        print(f"::warning::{error}; reading back what production serves")
    for attempt in range(12):
        try:
            after = production_served()
        except Refused:
            after = live
        if after["id"] != version_id:
            break
        if attempt < 11:
            time.sleep(5)
    else:
        raise Refused("production still serves the approved version undrained, or cannot be read")
    if require_tag(after, sha) != message or live_pool(after) != 0:
        raise Refused("production serves another version than this drain; Music may still be running")
    if unchanged_by_drain(after) != kept:
        raise Refused(f"version {after['id']} has pool 0 but differs from the approved one in more than its pool")
    return after


def backwards(action: str, live: str, sha: str, is_ancestor) -> str | None:
    """Why releasing `sha` would undo what production serves, the `live` commit put there by `action`, if it would.

    A drain is an operator stopping Music, so only a hand-dispatched
    `production` run ends it. Never ship an older commit over a newer one.
    """
    if action == "drain":
        return f"production was last drained at {live}; dispatch a production run to resume"
    if live != sha and is_ancestor(sha, live):
        return f"production serves {live}, which is newer"
    return None


def release_needed(base: tuple[str, str] | None, sha: str, is_ancestor, changed) -> tuple[bool, str]:
    """Whether `sha` should reach staging by itself, and why not if it should not."""
    if base is None:
        return True, "no earlier upload"
    live = base[1]
    if live == sha:
        return False, "this commit was already uploaded"
    if is_ancestor(sha, live):
        return False, f"{live} was uploaded, which is newer"
    if not changed(live, sha):
        return False, f"no Music input changed since {live}"
    return True, f"Music inputs changed since {live}"


def last_staging_upload(repo: str) -> tuple[str, str] | None:
    """Only a hint that saves a repeated staging upload. Production's state comes from production_release."""
    runs = json.loads(subprocess.run(
        ["gh", "api", "--method", "GET", f"repos/{repo}/actions/workflows/{Path(WORKFLOW).name}/runs",
         "-f", "event=workflow_dispatch", "-f", "status=success", "-f", "per_page=100"],
        check=True, capture_output=True, text=True).stdout).get("workflow_runs")
    if not isinstance(runs, list):
        raise Refused("could not read the Music runs")
    for run in sorted(runs, key=lambda run: str(run.get("created_at")), reverse=True):
        match = STAGING_TITLE.fullmatch(str(run.get("display_title")))
        if match and run.get("run_attempt") == 1:
            return match.group(1), match.group(2)
    return None


def git_says(*args: str) -> int:
    return subprocess.run(["git", *args], capture_output=True).returncode


def music_changed(old: str, new: str) -> bool:
    return git_says("diff", "--quiet", "--no-renames", old, new, "--", *RELEASE_INPUTS, *RELEASE_TESTS) != 0


def is_ancestor(old: str, new: str) -> bool:
    return git_says("merge-base", "--is-ancestor", old, new) == 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("check", choices=["live", "promote", "drain", "qualify", "deploy-followups", "catalogue", "needed", "forward", "baseline"])
    parser.add_argument("--env", choices=["staging", "production"], default="production")
    parser.add_argument("--sha", default="")
    parser.add_argument("--repo", default="")
    parser.add_argument("--pool", help="live: also require this served pool size, or the committed one")
    parser.add_argument("--run", help="live: also require this exact upload message; drain: the message to upload with")
    parser.add_argument("--version", help="live and drain: the Cloudflare version ID that must still be served")
    parser.add_argument("--expires", default="", help="drain: when the approval expires, in Unix seconds")
    parser.add_argument("--module", help="deploy-followups: upload this saved module instead of bundling the source")
    parser.add_argument("--production-holds", type=int, choices=range(4), default=0,
                        help="qualify: the largest production pool tolerated; staging arms only identities above it")
    args = parser.parse_args(argv)
    try:
        if args.check == "qualify":
            if committed_pool(tomllib.loads(Path(CONFIG).read_text()), "production") > args.production_holds:
                raise Refused(f"main commits a production pool above {args.production_holds}")
            require_separate_apps(os.environ.get("STAGING_APP_TOKENS", "").split(","), args.production_holds)
            print(f"production holds at most {args.production_holds} music identities, on other Discord apps than staging's")
            return 0
        if args.check == "baseline":
            print(f"live={json.dumps(production_release(args.repo), sort_keys=True)}")
            return 0
        if not re.fullmatch(r"[0-9a-f]{40}", args.sha):
            raise Refused("--sha must be a full 40-hex commit")
        if args.check == "needed":
            deploy, reason = release_needed(
                last_staging_upload(args.repo), args.sha, is_ancestor,
                music_changed)
            print(f"{'releasing' if deploy else 'skipping'} {args.sha}: {reason}")
            with open(os.environ["GITHUB_OUTPUT"], "a") as out:
                out.write(f"deploy={str(deploy).lower()}\n")
        elif args.check == "forward":
            live = production_release(args.repo)
            if reason := backwards(live["action"], live["sha"], args.sha, is_ancestor):
                raise Refused(reason)
            print(f"releasing {args.sha} does not go backwards")
        elif args.check == "catalogue":
            verify_catalogue(args.env, args.sha, args.repo)
        elif args.check == "deploy-followups":
            if not args.run:
                raise Refused("deploy-followups requires the current upload message")
            saved = [args.module, "--no-bundle"] if args.module else []
            subprocess.run(["npx", "--no-install", "wrangler", "deploy", *saved, "--config", FOLLOWUPS_CONFIG,
                            "--env", args.env, "--tag", args.sha, "--message", args.run], check=True)
            verify_followups(args.env, args.sha, args.run)
        elif args.check == "live":
            version = served(args.env)
            message = require_tag(version, args.sha)
            if args.version is not None and version["id"] != args.version:
                raise Refused(f"{args.env} serves version {version['id']}, not the approved {args.version}")
            if args.run is not None and message != args.run:
                raise Refused(f"{args.env} does not serve the version uploaded by {args.run!r}")
            pool = args.pool
            if pool == "committed":
                pool = str(committed_pool(tomllib.loads(Path(CONFIG).read_text()), args.env))
            if pool is not None and live_pool(version) != int(pool):
                raise Refused(f"{args.env} does not serve MUSIC_POOL_SIZE {pool}")
            print(f"{args.env} serves {version.get('id')} tagged {args.sha}")
        elif args.check == "promote":
            staging = served("staging")
            run_id = proven(staging, {"staging"}, args.sha, args.repo)["id"]
            if Path(FOLLOWUPS_CONFIG).is_file():
                verify_followups("staging", args.sha, f"music staging run {run_id}")
            pool = committed_pool(tomllib.loads(Path(CONFIG).read_text()), "production")
            require_handoff(pool, staging)
            print(f"staging serves {args.sha} from run {run_id}; production pool {pool} handoff verified")
        else:
            if not args.version or not args.run:
                raise Refused("drain requires the approved version and the current upload message")
            if not re.fullmatch(r"[1-9][0-9]{9}", args.expires):
                raise Refused("drain requires the approval's expiry in Unix seconds")
            after = drain(args.sha, args.version, args.repo, args.run, int(args.expires))
            print(f"production serves {after['id']}: {args.sha} with pool 0")
    except (Refused, subprocess.CalledProcessError, ValueError) as error:
        print(f"::error::Refusing music {args.check}: {error}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
