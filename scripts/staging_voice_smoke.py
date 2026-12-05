#!/usr/bin/env python3
"""Read-only staging-guild voice smoke harness: room-lifecycle probes (stdlib only).

Readiness scaffolding for the staging-guild voice room-lifecycle smoke. It
proves the preconditions the full two-human smoke will drive the moment the
voice command set is registered, and stays green (with SKIP verdicts) until
then. It never writes, never touches production, and sends no credentials
anywhere except the Authorization header Discord itself requires.

Phases, in order:

  worker     optional staging Worker health/readyz (explicit agent, no
             redirect, no credentials). Skipped when no --staging-url is
             given; fails on an ownership refusal or a mistruthful breakdown.
  registry   staging guild command list plus one per-command resource read
             for the control (rank) and every voice surface below.
  lifecycle  four room-lifecycle scaffolding probes evaluated against the
             registry result (no extra network):

    creator-create   needs /create; shape-checks its required name option.
    join-move        needs /create; voice-state join/move itself needs a
                     second human account in the staging voice channel, so
                     this probe attests scaffolding readiness only.
    kick-ballot      needs /kick in its voice (member) or moderation
                     (target, first-wins) shape; the ballot runs only after
                     an eligible moderation refusal in the latter case.
    room-cleanup     needs /create; attests the empty-room reconcile
                     expectation the full smoke will verify in the client.

The 17 pinned voice names are the freeze-receipt publish order (create,
setup, ping, invite, textchannels, access, reclaim, transfer, logging,
export, import, position, group, inheritpermissions, defaultlimit,
alwaysprivate, kick). The five newer room controls (name, private, public,
limit, unlimit) ride along as extended surfaces so the harness stays
accurate whether or not the pending registration includes them.

Registration identity contract: the list is admitted for every targeted
name before any resource is read: the name must appear on exactly one
entry, its id must be a canonical snowflake (ASCII decimal 1..2**64-1,
no sign, padding or path/query characters) carried by no other entry,
and the entry must name the fenced guild (when it names one) and a
canonical version. One malformed or ambiguous targeted entry fails that
command and leaves every other admitted command unread, so no resource
URL is built from an unadmitted id; a missing name skips only that
voice surface. The resource read must repeat the admitted id and name
and pass the same identity checks independently. Valid version drift
between the two reads is allowed and the receipt records the resource
(detail) version. Failure reasons are fixed vocabulary; stdout and the
receipt carry only admitted ids and versions, never remote text.

Guild fence (fail-closed, before any request): the run proceeds only when
the guild id is exactly the TWO Staging guild. The live guild, any other
guild, or a missing id refuses with exit 2 and no request is sent. The
Worker origin fence allows only the two-bot-next-staging workers.dev
origin; anything else refuses the same way.

Usage (live, read-only GETs):
  DISCORD_STAGING_BOT_TOKEN=... DISCORD_STAGING_GUILD_ID=... \\
      python3 scripts/staging_voice_smoke.py [--staging-url URL] [--evidence FILE]

Usage (offline fixtures, no network, no token):
  python3 scripts/staging_voice_smoke.py --mock [--evidence FILE]

Usage (offline room naming readbacks, no network, no token):
  python3 scripts/staging_voice_smoke.py --naming-observations FILE [--evidence FILE]
"""

import argparse
from dataclasses import dataclass
import http.client
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
from urllib.parse import urlsplit

from script_intake import (
    decode_json,
    decode_legacy_json,
    no_redirect_opener,
    read_with_overflow,
    unique_object as _unique_json_object,
)

# Pinned identity guards. Sources: crates/core/src/backup/guild_config.rs
# (TWO staging guild id, staging bot application id) and
# crates/cutover/src/lib.rs (live guild id). No snowflake may be added here
# without updating those authorities first.
STAGING_GUILD_ID = "1545644954272137297"
LIVE_GUILD_ID = "326474832151838730"
STAGING_APPLICATION_ID = "1469137636663758888"

API = "https://discord.com/api/v10"
CONTROL_COMMAND = "rank"
# Freeze-receipt publish order for the pending voice registration.
VOICE_COMMANDS = (
    "create", "setup", "ping", "invite", "textchannels", "access",
    "reclaim", "transfer", "logging", "export", "import", "position",
    "group", "inheritpermissions", "defaultlimit", "alwaysprivate", "kick",
)
# Newer room controls present in the current source; reported separately.
EXTENDED_COMMANDS = ("name", "private", "public", "limit", "unlimit")

BODY_CAP = 64 << 10
TIMEOUT_SECONDS = 10
DISCORD_USER_AGENT = "two-bot-next-staging-voice-smoke/1.0 (read-only)"
WORKER_USER_AGENT = "two-bot-next-staging-rollout/1.0"
STAGING_HOST = re.compile(r"two-bot-next-staging\.[a-z0-9-]+\.workers\.dev")
MOCK_TRANSPORT = "mock-local-fixtures"

# Per-surface allowlist for the Worker seam: required process/gateway plus
# legitimate optional database/token_invalid from the container's full
# breakdown. Anything else is refused with fixed vocabulary naming no
# component data.
WORKER_REQUIRED_COMPONENTS = ("process", "gateway")
WORKER_ALLOWED_COMPONENTS = frozenset({"process", "gateway", "database", "token_invalid"})

# Pending-registration marker carried on SKIP verdicts (fixed vocabulary).
AWAITING_REGISTRATION = "awaiting voice command registration"


# CPython's old default recursion limit, which bounded the C JSON decoder.
MAX_JSON_DEPTH = 1000


def _loads_bounded(raw, **kwargs):
    return decode_legacy_json(raw, max_depth=MAX_JSON_DEPTH, **kwargs)


class SmokeError(Exception):
    """A check's one-line failure reason (fixed vocabulary only)."""


class DuplicateKeyError(ValueError):
    """A JSON object repeats a key; the message never carries key/value data."""


def _reject_duplicate_keys(pairs):
    return _unique_json_object(pairs, error=DuplicateKeyError)


@dataclass(frozen=True)
class Result:
    name: str
    verdict: str  # "pass", "skip" or "fail"
    reason: str
    command_id: str | None = None
    version: str | None = None

    def line(self):
        return f"{self.verdict.upper()} {self.name}: {self.reason}"


def guild_fence(guild_id):
    """Allowlist exactly the TWO Staging guild; refuse everything else unread."""
    if not guild_id:
        raise SmokeError("refusing: no staging guild id given ($DISCORD_STAGING_GUILD_ID)")
    if guild_id == LIVE_GUILD_ID:
        raise SmokeError("refusing: live guild id must never be smoked")
    if guild_id != STAGING_GUILD_ID:
        raise SmokeError("refusing: not the TWO Staging guild id")
    return guild_id


def require_token(token):
    if not token:
        raise SmokeError("refusing: no staging bot token given ($DISCORD_STAGING_BOT_TOKEN)")
    return token


def staging_origin(url):
    """Allowlist the staging Worker origin; refuse everything else unread."""
    if not url:
        raise SmokeError("no staging Worker URL given (--staging-url or $STAGING_WORKER_URL)")
    try:
        parts = urlsplit(url)
    except ValueError:
        raise SmokeError("refusing: not the two-bot-next-staging workers.dev origin")
    try:
        port = parts.port
    except ValueError:
        raise SmokeError("refusing: not the two-bot-next-staging workers.dev origin")
    if (parts.scheme != "https" or port is not None or parts.username or parts.password
            or not STAGING_HOST.fullmatch(parts.hostname or "")
            or parts.path not in ("", "/") or parts.query or parts.fragment):
        raise SmokeError("refusing: not the two-bot-next-staging workers.dev origin")
    return f"https://{parts.hostname}"


def make_fetch(token):
    """Build the only Discord network function; the token never leaves this closure."""

    def fetch(url):
        request = urllib.request.Request(
            url,
            method="GET",
            headers={"Authorization": "Bot " + token,
                     "User-Agent": DISCORD_USER_AGENT,
                     "Cache-Control": "no-cache"},
        )
        try:
            with no_redirect_opener(
                redirect_error=lambda: SmokeError(
                    "refusing: authenticated read answered a redirect (not followed)"),
            ).open(
                    request, timeout=TIMEOUT_SECONDS) as response:
                return response.status, read_with_overflow(response, BODY_CAP)
        except urllib.error.HTTPError as error:
            return error.code, read_with_overflow(error, BODY_CAP)

    return fetch


def fetch_worker(url):
    """One Worker GET without redirects; returns (status, body bytes)."""
    opener = no_redirect_opener()
    request = urllib.request.Request(url, method="GET",
                                     headers={"User-Agent": WORKER_USER_AGENT,
                                              "Cache-Control": "no-cache"})
    try:
        with opener.open(request, timeout=TIMEOUT_SECONDS) as response:
            return response.status, read_with_overflow(response, BODY_CAP)
    except urllib.error.HTTPError as error:
        return error.code, read_with_overflow(error, BODY_CAP)


def get_json(fetch_fn, url):
    """One GET returning parsed JSON; transport/auth failures are SmokeErrors."""
    try:
        status, body = fetch_fn(url)
    except (OSError, http.client.HTTPException) as error:
        raise SmokeError(f"interactions endpoint did not respond ({error.__class__.__name__})")
    if status == 401:
        raise SmokeError("credential refused (401); rotation is an operator decision")
    if status == 403:
        raise SmokeError("staging application lacks access (403)")
    if status == 429:
        raise SmokeError("rate limited (429); rerun later")
    if status != 200:
        raise SmokeError(f"interactions endpoint answered {status}, expected 200")
    if len(body) > BODY_CAP:
        raise SmokeError("interactions endpoint answered over the body cap")
    try:
        return _loads_bounded(body, object_pairs_hook=_reject_duplicate_keys)
    except DuplicateKeyError:
        raise SmokeError("interactions endpoint answered 200 with duplicate JSON object keys")
    except (ValueError, UnicodeDecodeError, RecursionError):
        raise SmokeError("interactions endpoint answered 200 with invalid JSON")


def check_identity(fetch_fn):
    """The token must belong to the staging application; anything else refuses."""
    me = get_json(fetch_fn, API + "/users/@me")
    if not isinstance(me, dict) or me.get("id") != STAGING_APPLICATION_ID:
        raise SmokeError("refusing: token is not the staging application")
    return me["id"]


# Fixed vocabulary for the one registry outcome that is a SKIP for voice
# surfaces: the list entry is absent (registration pending). Every other
# FAIL (no id, disagreeing resource, wrong guild scope) is a real defect.
NOT_REGISTERED = "not registered in the staging guild"

# Discord snowflakes are unsigned 64-bit ids sent as decimal strings.
SNOWFLAKE_RE = re.compile(r"[1-9][0-9]{0,19}")
SNOWFLAKE_MAX = (1 << 64) - 1


def is_snowflake(value):
    """Canonical ASCII decimal 1..2**64-1 only: safe in a URL path and a receipt."""
    return (isinstance(value, str) and SNOWFLAKE_RE.fullmatch(value) is not None
            and int(value) <= SNOWFLAKE_MAX)


def identity_fault(command, guild_id):
    """Fixed phrase for a command object with no usable identity, or None.

    E1 scope is the registration binding (guild scope when named, canonical
    version); the staging-application and slash-type pins stay on the
    automation copy.
    """
    if "guild_id" in command and command["guild_id"] != guild_id:
        return "is not scoped to the staging guild"
    if not is_snowflake(command.get("version")):
        return "carries no valid version"
    return None


def admit_entry(guild_id, entries, name):
    """List-stage admission: (command id, None) or (None, fixed failure reason)."""
    matches = [c for c in entries if isinstance(c, dict) and c.get("name") == name]
    if not matches:
        return None, NOT_REGISTERED
    if len(matches) > 1:
        return None, "registered more than once under this name"
    entry = matches[0]
    command_id = entry.get("id")
    if not is_snowflake(command_id):
        return None, "registered entry carries no valid command id"
    if sum(isinstance(c, dict) and c.get("id") == command_id for c in entries) > 1:
        return None, "registered command id is shared with another entry"
    fault = identity_fault(entry, guild_id)
    if fault is not None:
        return None, "registered entry " + fault
    return command_id, None


def read_command(fetch_fn, app_id, guild_id, name, command_id):
    """Read an admitted command's own resource and bind it to the list entry."""
    detail = get_json(
        fetch_fn,
        f"{API}/applications/{app_id}/guilds/{guild_id}/commands/{command_id}",
    )
    if (not isinstance(detail, dict) or detail.get("name") != name
            or detail.get("id") != command_id):
        return (Result(name, "fail", "command resource disagrees with the list entry",
                       command_id=command_id),
                None)
    fault = identity_fault(detail, guild_id)
    if fault is not None:
        return (Result(name, "fail", "command resource " + fault,
                       command_id=command_id),
                None)
    # The detail version is admitted on its own; drift from the list is allowed.
    version = detail["version"]
    return (Result(name, "pass",
                   f"registered in the staging guild (version {version})",
                   command_id=command_id, version=version),
            detail)


def check_command(fetch_fn, app_id, guild_id, entries, name):
    """Read one command's registration: list entry plus its own resource."""
    command_id, reason = admit_entry(guild_id, entries, name)
    if command_id is None:
        return Result(name, "fail", reason), None
    return read_command(fetch_fn, app_id, guild_id, name, command_id)


def option_named(detail, option_name, option_type=None):
    """Find one option by name (and optional Discord type int) in a command detail."""
    options = detail.get("options") if isinstance(detail, dict) else None
    if not isinstance(options, list):
        return None
    for option in options:
        if not isinstance(option, dict) or option.get("name") != option_name:
            continue
        if option_type is not None and option.get("type") != option_type:
            continue
        return option
    return None


def parse_worker_readyz(status, report):
    """Validate the Worker /readyz breakdown and return the component state.

    Duplicate component names are refused before any readiness analysis so a
    later entry cannot mask an earlier one (last-wins would conceal a down).
    Raises SmokeError with a fixed vocabulary reason; the response body is
    never echoed.
    """
    if isinstance(report, dict) and report.get("error"):
        raise SmokeError(f"GET /readyz refused with error {report.get('error')!r:.40}")
    components = report.get("components") if isinstance(report, dict) else None
    if (not isinstance(components, list) or not components
            or not all(isinstance(c, list) and len(c) == 2
                       and isinstance(c[0], str) and c[0]
                       and c[1] in ("ready", "starting", "down") for c in components)):
        raise SmokeError("GET /readyz answered without the components breakdown")
    names = [c[0] for c in components]
    if len(set(names)) != len(names):
        raise SmokeError("GET /readyz repeats a component name")
    if any(name not in WORKER_ALLOWED_COMPONENTS for name in names):
        raise SmokeError("GET /readyz carries an unknown component name")
    seen = set(names)
    missing = [name for name in WORKER_REQUIRED_COMPONENTS if name not in seen]
    if missing:
        raise SmokeError(f"GET /readyz breakdown lacks {', '.join(missing)}")
    return dict(components)


def check_worker(origin):
    """Read-only Worker liveness + readiness shape; refusals and lies fail."""
    try:
        status, body = fetch_worker(origin + "/health")
    except (OSError, http.client.HTTPException) as error:
        return [Result("worker-health", "fail",
                       f"GET /health did not respond ({error.__class__.__name__})")], None
    if len(body) > BODY_CAP:
        return [Result("worker-health", "fail", "GET /health answered over the body cap")], None
    try:
        health = _loads_bounded(body, object_pairs_hook=_reject_duplicate_keys)
    except DuplicateKeyError:
        return [Result("worker-health", "fail",
                       "GET /health carries duplicate JSON object keys")], None
    except (ValueError, UnicodeDecodeError, RecursionError):
        return [Result("worker-health", "fail", "GET /health answered without JSON")], None
    results = []
    if status == 200 and health == {"status": "ok"}:
        results.append(Result("worker-health", "pass", "GET /health 200 {\"status\": \"ok\"}"))
    else:
        results.append(Result("worker-health", "fail",
                              f"GET /health answered {status} without {{\"status\": \"ok\"}}"))
        return results, None
    try:
        status, body = fetch_worker(origin + "/readyz")
    except (OSError, http.client.HTTPException) as error:
        results.append(Result("worker-readyz", "fail",
                              f"GET /readyz did not respond ({error.__class__.__name__})"))
        return results, None
    if len(body) > BODY_CAP:
        results.append(Result("worker-readyz", "fail", "GET /readyz answered over the body cap"))
        return results, None
    try:
        report = _loads_bounded(body, object_pairs_hook=_reject_duplicate_keys)
    except DuplicateKeyError:
        results.append(Result("worker-readyz", "fail",
                              "GET /readyz carries duplicate JSON object keys"))
        return results, None
    except (ValueError, UnicodeDecodeError, RecursionError):
        results.append(Result("worker-readyz", "fail", "GET /readyz answered without JSON"))
        return results, None
    try:
        state = parse_worker_readyz(status, report)
    except SmokeError as error:
        results.append(Result("worker-readyz", "fail", str(error)))
        return results, None
    ready = all(value == "ready" for value in state.values())
    expected = 200 if ready else 503
    if status != expected:
        results.append(Result("worker-readyz", "fail",
                              f"GET /readyz {status} disagrees with its breakdown"))
        return results, None
    build = ""
    if isinstance(report.get("build_revision"), str):
        build = f" (build {report['build_revision']:.20})"
    summary = ", ".join(f"{k}={v}" for k, v in state.items())
    results.append(Result("worker-readyz", "pass", f"GET /readyz {status}: {summary}{build}"))
    return results, {"ready": ready, "components": state,
                     "build_revision": report.get("build_revision")
                     if isinstance(report.get("build_revision"), str) else None}


def lifecycle_probes(details_by_name, present_names):
    """Evaluate the four scaffolding probes against the registry result (no I/O).

    `present_names` carries every command the list entry named, whether or
    not its resource read succeeded; `details_by_name` carries only the
    resources that read clean. A present-but-unreadable command is a FAIL in
    the registry phase, so the lifecycle probes must not report it as
    merely awaiting registration.
    """
    probes = []

    def registered(name):
        return name in present_names

    # A present-but-unreadable command (registry FAIL above) fails its
    # lifecycle probes too: scaffolding is not ready until the registry is.
    unreadable = "is registered but its resource did not read clean; see the registry phase"
    # 1. creator-channel create: needs /create with its required name option.
    if not registered("create"):
        probes.append(Result("creator-create", "skip",
                             f"/create {AWAITING_REGISTRATION}; full smoke reruns on arrival"))
    elif "create" not in details_by_name:
        probes.append(Result("creator-create", "fail", f"/create {unreadable}"))
    else:
        option = option_named(details_by_name["create"], "name", 3)
        if option is not None and option.get("required") is True:
            probes.append(Result("creator-create", "pass",
                                 "/create shape ready (required name option); full smoke reruns on arrival"))
        else:
            probes.append(Result("creator-create", "fail",
                                 "/create registered without its required name option"))

    # 2. join/move: gateway voice-state, needs a second human account; the
    # harness attests scaffolding readiness once /create exists.
    if not registered("create"):
        probes.append(Result("join-move", "skip",
                             f"/create {AWAITING_REGISTRATION}; join/move needs a second human account"))
    elif "create" not in details_by_name:
        probes.append(Result("join-move", "fail", f"/create {unreadable}"))
    else:
        probes.append(Result("join-move", "pass",
                             "scaffolding ready (/create present); live join/move needs a second human account"))

    # 3. kick vote-ballot: needs /kick in either known shape. Moderation's
    # /kick (required `target`) wins the first-wins merge, so the registered
    # command is moderation's whenever moderation publishes; the voice ballot
    # then runs only after an eligible moderation refusal (router-first).
    if not registered("kick"):
        probes.append(Result("kick-ballot", "skip",
                             f"/kick {AWAITING_REGISTRATION}; ballot scaffolding reruns on arrival"))
    else:
        detail = details_by_name.get("kick")
        voice = option_named(detail, "member", 6)
        moderation = option_named(detail, "target", 6)
        if voice is not None and voice.get("required") is True:
            probes.append(Result("kick-ballot", "pass",
                                 "/kick shape ready (voice member option); ballot scaffolding reruns on arrival"))
        elif moderation is not None and moderation.get("required") is True:
            probes.append(Result("kick-ballot", "pass",
                                 "/kick is moderation's (target option, first-wins); "
                                 "ballot runs after an eligible moderation refusal"))
        else:
            probes.append(Result("kick-ballot", "fail",
                                 "/kick registered with neither the voice nor the moderation shape"))

    # 4. room cleanup: empty-room reconcile once rooms exist; needs /create.
    if not registered("create"):
        probes.append(Result("room-cleanup", "skip",
                             f"/create {AWAITING_REGISTRATION}; empty-room reconcile reruns on arrival"))
    elif "create" not in details_by_name:
        probes.append(Result("room-cleanup", "fail", f"/create {unreadable}"))
    else:
        probes.append(Result("room-cleanup", "pass",
                             "scaffolding ready (/create present); empty-room reconcile reruns in the full smoke"))
    return probes


def fixture_entry(index, name):
    """One mock registry entry with a stable fake id and version."""
    return {"id": f"{3000000000000000000 + index}", "name": name, "type": 1,
            "guild_id": STAGING_GUILD_ID, "version": f"{4000000000000000000 + index}",
            "options": MOCK_OPTIONS.get(name, [])}


MOCK_OPTIONS = {
    "create": [{"name": "name", "description": "Name for the new creator channel",
                "type": 3, "required": True, "max_length": 100}],
    "kick": [{"name": "member", "description": "Room occupant to put to a vote",
              "type": 6, "required": True},
             {"name": "reason", "description": "Why the vote was started",
              "type": 3, "max_length": 512}],
}


def fixture_commands():
    """Mock registry: control plus the full voice and extended surfaces."""
    names = [CONTROL_COMMAND, *VOICE_COMMANDS, *EXTENDED_COMMANDS]
    return [fixture_entry(index, name) for index, name in enumerate(names)]


def fixture_fetch(commands=None):
    """Mock transport over local fixtures: URL in, (status, body) out."""
    entries = commands if commands is not None else fixture_commands()
    app_url = f"{API}/applications/{STAGING_APPLICATION_ID}/guilds/{STAGING_GUILD_ID}/commands"
    routes = {
        f"{API}/users/@me": (200, json.dumps(
            {"id": STAGING_APPLICATION_ID, "username": "fixture"}).encode()),
        app_url: (200, json.dumps(entries).encode()),
    }
    for command in entries:
        routes[f"{app_url}/{command['id']}"] = (200, json.dumps(command).encode())

    def fetch(url):
        if url not in routes:
            raise SmokeError(f"interactions endpoint has no fixture route for {url}")
        return routes[url]

    return fetch


def run(guild_id, token, fetch_fn, worker_url=None, worker_fetch=None):
    """Fence first, then Worker (optional), identity, registry, lifecycle."""
    try:
        guild = guild_fence(guild_id)
    except SmokeError as error:
        return None, [Result("guild-fence", "fail", str(error))]
    worker_results = []
    worker_info = None
    if worker_url:
        try:
            origin = staging_origin(worker_url)
        except SmokeError as error:
            return None, [Result("worker-origin", "fail", str(error))]
        if worker_fetch is not None:
            worker_results, worker_info = worker_fetch(origin)
        else:
            worker_results, worker_info = check_worker(origin)
        if any(r.verdict == "fail" for r in worker_results):
            return {"application_id": STAGING_APPLICATION_ID, "guild_id": guild,
                    "worker": worker_info}, worker_results
    else:
        worker_results = [Result("worker", "skip", "no staging Worker URL given; registry-only run")]
    # The mock transport carries no credential; every live path requires one,
    # even when tests inject a fake fetch (mirrors the automation read smoke).
    if token != "mock":
        try:
            require_token(token)
        except SmokeError as error:
            return None, [Result("guild-fence", "fail", str(error))]
    fetch = fetch_fn if fetch_fn is not None else make_fetch(token)
    try:
        app_id = check_identity(fetch)
        entries = get_json(fetch, f"{API}/applications/{app_id}/guilds/{guild}/commands")
        if not isinstance(entries, list):
            raise SmokeError("command list answered 200 without a list")
        # Admit every target before the first resource read: one malformed or
        # ambiguous entry means the list itself is not trusted for any URL.
        targets = (CONTROL_COMMAND, *VOICE_COMMANDS, *EXTENDED_COMMANDS)
        admitted = [admit_entry(guild, entries, name) for name in targets]
        trusted = all(command_id is not None or reason == NOT_REGISTERED
                      for command_id, reason in admitted)
        command_results = []
        details_by_name = {}
        present_names = set()
        for name, (command_id, reason) in zip(targets, admitted):
            if command_id is None:
                result, detail = Result(name, "fail", reason), None
            elif not trusted:
                result, detail = Result(
                    name, "fail",
                    "not read: another targeted entry failed list admission",
                    command_id=command_id), None
            else:
                result, detail = read_command(fetch, app_id, guild, name, command_id)
            if result.reason != NOT_REGISTERED:
                present_names.add(name)
            # Voice surfaces are pending registration: only the absent entry
            # is a SKIP. A present-but-wrong registration stays a FAIL.
            if (result.verdict == "fail" and name != CONTROL_COMMAND
                    and result.reason == NOT_REGISTERED):
                result = Result(name, "skip", f"{result.reason} ({AWAITING_REGISTRATION})")
            command_results.append(result)
            if detail is not None:
                details_by_name[name] = detail
    except SmokeError as error:
        return None, worker_results + [Result("interactions", "fail", str(error))]
    return ({"application_id": app_id, "guild_id": guild, "worker": worker_info},
            worker_results + command_results + lifecycle_probes(details_by_name, present_names))


def evidence_shape(results):
    """Allowlisted receipt: names, verdicts and shape tokens only."""
    return [{"check": r.name, "verdict": r.verdict, "detail": r.reason,
             "command_id": r.command_id, "version": r.version} for r in results]


def valid_room_name(value):
    return isinstance(value, str) and 0 < len(value) <= 100 and bool(value.strip())


def read_naming_observations(path):
    try:
        with open(path, "rb") as source:
            raw = read_with_overflow(source, BODY_CAP)
    except OSError:
        raise SmokeError("could not read naming observations") from None
    if len(raw) > BODY_CAP:
        raise SmokeError("naming observations exceed the body cap")
    try:
        report = decode_json(raw)
    except (ValueError, RecursionError):
        raise SmokeError("invalid naming observations JSON") from None
    return validate_naming_observations(report)


def validate_naming_observations(report):
    if not isinstance(report, dict) or report.keys() != {"occupied_name", "empty_name", "readbacks"}:
        raise SmokeError("expected occupied and empty names and ordered readbacks")
    occupied, empty, readbacks = report["occupied_name"], report["empty_name"], report["readbacks"]
    if not valid_room_name(occupied) or not valid_room_name(empty) or occupied == empty:
        raise SmokeError("expected two distinct room names")
    if not isinstance(readbacks, list) or len(readbacks) != 3:
        raise SmokeError("expected three readback slots")

    room_id = None
    previous_time = 0
    for row in readbacks:
        if row is None:
            continue
        if (not isinstance(row, dict) or row.keys() != {"room_id", "observed_at_ms", "humans", "name"}
                or not is_snowflake(row["room_id"]) or not valid_room_name(row["name"])
                or type(row["humans"]) is not int or row["humans"] < 0
                or type(row["observed_at_ms"]) is not int or row["observed_at_ms"] <= 0):
            raise SmokeError("invalid room readback")
        if room_id is not None and row["room_id"] != room_id:
            raise SmokeError("readbacks name different rooms")
        if row["observed_at_ms"] <= previous_time:
            raise SmokeError("readback times do not increase")
        room_id = row["room_id"]
        previous_time = row["observed_at_ms"]
    return occupied, empty, readbacks


def naming_transition(check, before, after):
    if False in (before, after):
        return Result(check, "fail", "readback disagrees with expected occupancy or name")
    if None in (before, after):
        return Result(check, "skip", "transition readback is incomplete")
    return Result(check, "pass", "expected name change read back on the same room")


def evaluate_naming_observations(occupied, empty, readbacks):
    before, vacant, after = [
        None if row is None else (row["humans"] > 0) == has_humans and row["name"] == name
        for row, has_humans, name in zip(readbacks, (True, False, True), (occupied, empty, occupied))
    ]
    return [naming_transition("empty-room-rename", before, vacant),
            naming_transition("occupied-room-return", vacant, after)]


def run_naming_observations(source, evidence):
    # Keep the original observations when the requested receipt path aliases them.
    try:
        same_path = os.path.realpath(source) == os.path.realpath(evidence)
        if not same_path:
            try:
                same_path = os.path.samefile(source, evidence)
            except FileNotFoundError:
                pass
    except OSError:
        print("FAIL room-naming-input: could not check observation and receipt paths")
        return 1
    if same_path:
        print("FAIL room-naming-input: observation and receipt paths must differ")
        return 1

    try:
        occupied, empty, readbacks = read_naming_observations(source)
    except SmokeError as error:
        results = [Result("room-naming-input", "fail", str(error))]
    else:
        results = evaluate_naming_observations(occupied, empty, readbacks)
    for result in results:
        print(result.line())
    verdicts = {result.verdict for result in results}
    if "fail" in verdicts:
        outcome, code = "fail", 1
    elif "skip" in verdicts:
        outcome, code = "incomplete", 3
    else:
        outcome, code = "pass", 0
    receipt = {"transport": "offline-naming-observations", "checks": evidence_shape(results),
               "result": outcome}
    return write_evidence(evidence, receipt) or code


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--guild-id",
                        default=os.environ.get("DISCORD_STAGING_GUILD_ID"),
                        help="staging guild id (default: $DISCORD_STAGING_GUILD_ID)")
    parser.add_argument("--staging-url",
                        default=os.environ.get("STAGING_WORKER_URL"),
                        help="staging Worker origin (default: $STAGING_WORKER_URL; omit for registry-only)")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--mock", action="store_true",
                      help="drive the endpoint shape against local fixtures "
                           "(no network, no token; ignores --staging-url)")
    mode.add_argument("--naming-observations",
                      help="check ordered room naming readbacks from a local JSON file (offline)")
    parser.add_argument("--evidence", help="receipt path (defaults to a file for the selected mode)")
    args = parser.parse_args(argv)
    if args.evidence is None:
        args.evidence = ("staging-voice-naming-evidence.json" if args.naming_observations is not None
                         else "staging-voice-smoke-evidence.json")
    return args


def write_evidence(path, receipt):
    try:
        with open(path, "w", encoding="utf-8") as handle:
            json.dump(receipt, handle, indent=2)
            handle.write("\n")
    except OSError as error:
        print(f"staging voice smoke failed: evidence not written ({error.__class__.__name__})")
        return 1
    return 0


def main(argv=None, fetch_fn=None, worker_fetch=None):
    args = parse_args(argv)
    if args.naming_observations is not None:
        return run_naming_observations(args.naming_observations, args.evidence)
    token = os.environ.get("DISCORD_STAGING_BOT_TOKEN", "")
    if args.mock:
        # Mock mode is fully offline: --staging-url is ignored so the
        # evidence label never covers live Worker GETs.
        fetch = fetch_fn if fetch_fn is not None else fixture_fetch()
        origin, results = run(args.guild_id or STAGING_GUILD_ID, "mock", fetch,
                              None, None)
        transport = MOCK_TRANSPORT
    else:
        if fetch_fn is None and not token:
            origin, results = run(args.guild_id, token, None, args.staging_url, worker_fetch)
        else:
            fetch = fetch_fn if fetch_fn is not None else make_fetch(token)
            origin, results = run(args.guild_id, token, fetch, args.staging_url, worker_fetch)
        transport = "live-discord-gets"
    for result in results:
        print(result.line())
    passed = sum(r.verdict == "pass" for r in results)
    skipped = sum(r.verdict == "skip" for r in results)
    failed = sum(r.verdict == "fail" for r in results)
    print(f"staging voice smoke: {passed} pass, {skipped} skip, {failed} fail ({transport})")
    if origin is None:
        # Fence, credential or endpoint refusal: nothing to attest.
        fence = any(r.name in ("guild-fence", "worker-origin") for r in results)
        return 2 if fence else 1
    worker_url = None if args.mock else (args.staging_url or None)
    receipt = {"application_id": origin["application_id"],
               "guild_id": origin["guild_id"],
               "transport": transport,
               "utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
               "worker_url": worker_url,
               "checks": evidence_shape(results),
               "result": "pass" if not failed else "fail"}
    return write_evidence(args.evidence, receipt) or int(bool(failed))


if __name__ == "__main__":
    sys.exit(main())
