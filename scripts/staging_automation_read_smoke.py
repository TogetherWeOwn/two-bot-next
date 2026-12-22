#!/usr/bin/env python3
"""Read-only staging smoke for automation command read paths (stdlib only)."""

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

from script_intake import (
    decode_legacy_json,
    no_redirect_opener,
    read_with_overflow,
    unique_object as _unique_json_object,
)

STAGING_GUILD_ID = "1545644954272137297"
LIVE_GUILD_ID = "326474832151838730"
STAGING_APPLICATION_ID = "1469137636663758888"

API = "https://discord.com/api/v10"
CONTROL_COMMAND = "rank"
AUTOMATION_COMMANDS = ("command-list", "schedule-list", "feed-list")
BODY_CAP = 64 << 10
TIMEOUT_SECONDS = 10
USER_AGENT = "two-bot-next-staging-automation-read-smoke/1.0 (read-only)"
# Discord snowflakes are unsigned 64-bit ids sent as decimal strings.
SNOWFLAKE_RE = re.compile(r"[1-9][0-9]{0,19}")
SNOWFLAKE_MAX = (1 << 64) - 1
SLASH_COMMAND_TYPE = 1
NOT_REGISTERED = "not registered in the staging guild"


MAX_JSON_DEPTH = 1000


def _loads_bounded(raw, **kwargs):
    return decode_legacy_json(raw, max_depth=MAX_JSON_DEPTH, **kwargs)


class SmokeError(Exception):
    """A check's one-line failure reason (fixed vocabulary only)."""


class DuplicateKeyError(ValueError):
    """A JSON object repeats a key; the message never carries key/value data."""


def _reject_duplicate_keys(pairs):
    return _unique_json_object(pairs, error=DuplicateKeyError)


def is_snowflake(value):
    return (isinstance(value, str) and SNOWFLAKE_RE.fullmatch(value) is not None
            and int(value) <= SNOWFLAKE_MAX)


@dataclass(frozen=True)
class Result:
    name: str
    ok: bool
    reason: str
    command_id: str | None = None
    version: str | None = None

    def line(self):
        return f"{'PASS' if self.ok else 'FAIL'} {self.name}: {self.reason}"


def guild_fence(guild_id):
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


def make_fetch(token):

    def fetch(url):
        request = urllib.request.Request(
            url,
            method="GET",
            headers={"Authorization": "Bot " + token,
                     "User-Agent": USER_AGENT,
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


def get_json(fetch_fn, url):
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
        value = _loads_bounded(body, object_pairs_hook=_reject_duplicate_keys)
    except DuplicateKeyError:
        raise SmokeError("interactions endpoint answered 200 with duplicate JSON keys")
    except (ValueError, UnicodeDecodeError, RecursionError):
        raise SmokeError("interactions endpoint answered 200 with invalid JSON")
    return value


def check_identity(fetch_fn):
    me = get_json(fetch_fn, API + "/users/@me")
    if not isinstance(me, dict) or me.get("id") != STAGING_APPLICATION_ID:
        raise SmokeError("refusing: token is not the staging application")
    return me["id"]


def identity_fault(command, app_id, guild_id):
    if command.get("application_id") != app_id:
        return "is not owned by the staging application"
    if "guild_id" in command and command["guild_id"] != guild_id:
        return "is not scoped to the staging guild"
    kind = command.get("type", SLASH_COMMAND_TYPE)
    if type(kind) is not int or kind != SLASH_COMMAND_TYPE:
        return "is not a slash command"
    if not is_snowflake(command.get("version")):
        return "carries no valid version"
    return None


def admit_entry(app_id, guild_id, entries, name):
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
    fault = identity_fault(entry, app_id, guild_id)
    if fault is not None:
        return None, "registered entry " + fault
    return command_id, None


def read_command(fetch_fn, app_id, guild_id, name, command_id):
    detail = get_json(
        fetch_fn,
        f"{API}/applications/{app_id}/guilds/{guild_id}/commands/{command_id}",
    )
    if (not isinstance(detail, dict) or detail.get("name") != name
            or detail.get("id") != command_id):
        return Result(name, False, "command resource disagrees with the list entry",
                      command_id=command_id)
    fault = identity_fault(detail, app_id, guild_id)
    if fault is not None:
        return Result(name, False, "command resource " + fault, command_id=command_id)
    version = detail["version"]
    return Result(name, True, f"registered in the staging guild (version {version})",
                  command_id=command_id, version=version)


def check_command(fetch_fn, app_id, guild_id, entries, name):
    command_id, reason = admit_entry(app_id, guild_id, entries, name)
    if command_id is None:
        return Result(name, False, reason)
    return read_command(fetch_fn, app_id, guild_id, name, command_id)


def run(guild_id, token, fetch_fn=None):
    try:
        guild = guild_fence(guild_id)
        require_token(token)
    except SmokeError as error:
        return None, [Result("guild-fence", False, str(error))]
    fetch = fetch_fn if fetch_fn is not None else make_fetch(token)
    try:
        app_id = check_identity(fetch)
        entries = get_json(fetch, f"{API}/applications/{app_id}/guilds/{guild}/commands")
        if not isinstance(entries, list):
            raise SmokeError("command list answered 200 without a list")
        targets = (CONTROL_COMMAND, *AUTOMATION_COMMANDS)
        admitted = [admit_entry(app_id, guild, entries, name) for name in targets]
        trusted = all(command_id is not None or reason == NOT_REGISTERED
                      for command_id, reason in admitted)
        results = []
        for name, (command_id, reason) in zip(targets, admitted):
            if command_id is None:
                results.append(Result(name, False, reason))
            elif not trusted:
                results.append(Result(name, False,
                                      "not read: another targeted entry failed list admission",
                                      command_id=command_id))
            else:
                results.append(read_command(fetch, app_id, guild, name, command_id))
    except SmokeError as error:
        return None, [Result("interactions", False, str(error))]
    return {"application_id": app_id, "guild_id": guild}, results


def evidence_shape(results):
    return [{"command": result.name, "verdict": "pass" if result.ok else "fail",
             "detail": result.reason, "command_id": result.command_id,
             "version": result.version} for result in results]


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--guild-id",
                        default=os.environ.get("DISCORD_STAGING_GUILD_ID"),
                        help="staging guild id (default: $DISCORD_STAGING_GUILD_ID)")
    parser.add_argument("--evidence", default="staging-automation-read-smoke-evidence.json",
                        help="receipt path written when the fetch phase completes")
    return parser.parse_args(argv)


def main(argv=None, fetch_fn=None):
    args = parse_args(argv)
    token = os.environ.get("DISCORD_STAGING_BOT_TOKEN", "")
    origin, results = run(args.guild_id, token, fetch_fn)
    for result in results:
        print(result.line())
    failed = sum(not result.ok for result in results)
    print(f"staging automation read smoke: {len(results) - failed}/{len(results)} checks passed")
    if origin is None:
        return 2 if any(r.name == "guild-fence" for r in results) else 1
    receipt = {"application_id": origin["application_id"],
               "guild_id": origin["guild_id"],
               "utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
               "commands": evidence_shape(results),
               "result": "pass" if not failed else "fail"}
    try:
        with open(args.evidence, "w", encoding="utf-8") as handle:
            json.dump(receipt, handle, indent=2)
            handle.write("\n")
    except OSError as error:
        print(f"staging automation read smoke failed: evidence not written ({error.__class__.__name__})")
        return 1
    return 0 if not failed else 1


if __name__ == "__main__":
    sys.exit(main())
