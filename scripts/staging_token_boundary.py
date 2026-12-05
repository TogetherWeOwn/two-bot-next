#!/usr/bin/env python3
"""Prove the staging Cloudflare deploy token cannot reach the production Workers (#3051).

The `staging` environment's token is scoped to the staging Worker scripts, so
Cloudflare must answer 403 for every production script, for a read and for a
write. The write probe sends an empty multipart body (no metadata and no module), so
an unexpectedly authorized token gets a 400 validation error and changes
nothing. Any answer other than 403 on a production script fails the check, as
does a staging script the token cannot reach (a revoked token would otherwise
look "safe").

Run with CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN (the staging token) in
the environment. With PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN also set, every other
Worker the account lists is probed too, so a renamed or new Worker cannot hide
behind a name that never existed. Prints Worker names and HTTP statuses only.
"""

from __future__ import annotations

import http.client
import json
import os
import re
import sys
import urllib.error
import urllib.request

import script_intake

API = "https://api.cloudflare.com/client/v4"
STAGING_WORKERS = ("two-bot-next-staging", "two-music-staging", "two-music-followups-staging")
PRODUCTION_WORKERS = (
    "two-bot-next-production", "two-music-production", "two-music-followups-production",
    "two-web-next-production", "two-go-links",
)
# An empty multipart body: no metadata part and no module, so there is nothing to
# deploy. Authorization is checked first, so only an unauthorized caller sees 403.
NEVER_VALID_UPLOAD = b"--b--\r\n"


class Refused(Exception):
    pass


def _status(request: urllib.request.Request) -> int:
    opener = script_intake.no_redirect_opener(use_proxy=False)
    try:
        with opener.open(request, timeout=30) as response:
            return response.status
    except urllib.error.HTTPError as error:
        error.close()
        return error.code
    except (OSError, ValueError, http.client.HTTPException) as error:
        raise Refused("could not reach Cloudflare") from error


def probe(account: str, token: str, name: str, write: bool) -> int:
    base = f"{API}/accounts/{account}/workers/scripts/{name}"
    headers = {"Authorization": f"Bearer {token}", "Cache-Control": "no-cache"}
    if write:
        headers["Content-Type"] = "multipart/form-data; boundary=b"
        request = urllib.request.Request(f"{base}/versions", data=NEVER_VALID_UPLOAD, method="POST", headers=headers)
    else:
        request = urllib.request.Request(f"{base}/settings", headers=headers)
    return _status(request)


def containers_read_status(account: str, token: str) -> int:
    """Known residual: Containers permissions are account-wide, not per application.

    Reported for the record and never a failure on its status code, so a
    scoped-down future token shows up as a 403 here.
    """
    request = urllib.request.Request(
        f"{API}/accounts/{account}/containers/applications",
        headers={"Authorization": f"Bearer {token}", "Cache-Control": "no-cache"},
    )
    return _status(request)


def listed_workers(account: str, token: str) -> list[str]:
    """Every Worker script the account hosts, read with the production probe token.

    A scoped token answers 403 for a script that does not exist as well, so the
    fixed production names alone cannot prove a name is real or that a new
    production Worker is out of reach.
    """
    request = urllib.request.Request(
        f"{API}/accounts/{account}/workers/scripts",
        headers={"Authorization": f"Bearer {token}", "Cache-Control": "no-cache"},
    )
    opener = script_intake.no_redirect_opener(use_proxy=False)
    try:
        with opener.open(request, timeout=30) as response:
            body = script_intake.decode_json(script_intake.read_with_overflow(response, 1 << 20).decode())
    except (OSError, ValueError, http.client.HTTPException) as error:
        raise Refused("could not list the account's Workers") from error
    names = [item.get("id") for item in body.get("result", []) if isinstance(item, dict)]
    if not names or not all(isinstance(name, str) and re.fullmatch(r"[A-Za-z0-9_-]{1,63}", name) for name in names):
        raise Refused("the Worker listing was not usable")
    return sorted(names)


def check(account: str, token: str, status=None, others=()) -> list[str]:
    """Failures, empty when the token is confined to the staging Workers.

    `others` are the account's remaining listed Workers; each must be refused too.
    """
    status = status or probe
    failures = []
    for name in STAGING_WORKERS:
        if status(account, token, name, False) != 200:
            failures.append(f"{name}: the token cannot read its own staging Worker")
    for name in dict.fromkeys((*PRODUCTION_WORKERS, *others)):
        for write in (False, True):
            code = status(account, token, name, write)
            if code != 403:
                failures.append(f"{name}: {'write' if write else 'read'} probe answered {code}, expected 403")
    return failures


def main() -> int:
    account = os.environ.get("CLOUDFLARE_ACCOUNT_ID", "")
    token = os.environ.get("CLOUDFLARE_API_TOKEN", "")
    # A malformed token could echo into a header error; only a plain token is used.
    if not re.fullmatch(r"[0-9a-f]{32}", account) or not re.fullmatch(r"[A-Za-z0-9_-]{20,200}", token):
        print("::error::Cloudflare account and staging token are required", file=sys.stderr)
        return 1
    probe_token = os.environ.get("PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN", "")
    if probe_token and not re.fullmatch(r"[A-Za-z0-9_-]{20,200}", probe_token):
        print("::error::the production probe token is malformed", file=sys.stderr)
        return 1
    try:
        others = [name for name in listed_workers(account, probe_token) if name not in STAGING_WORKERS] \
            if probe_token else []
        failures = check(account, token, others=others)
        try:
            containers = containers_read_status(account, token)
        except Refused:
            containers = None
    except Refused as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    report = {
        "staging": list(STAGING_WORKERS), "production_denied": list(PRODUCTION_WORKERS), "failures": failures,
        "residual_containers_applications_read": containers,
        "listed_workers_probed": len(others),
    }
    print(json.dumps(report, sort_keys=True))
    for failure in failures:
        print(f"::error::{failure}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
