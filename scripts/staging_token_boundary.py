#!/usr/bin/env python3
"""Prove the staging Cloudflare deploy token cannot reach the production Workers (#3051).

The `staging` environment's token is scoped to the staging Worker scripts, so
Cloudflare must answer 403 for every production script, for a read and for a
write. The write probe sends an upload that can never succeed (no metadata), so
an unexpectedly authorized token gets a 400 validation error and changes
nothing. Any answer other than 403 on a production script fails the check, as
does a staging script the token cannot reach (a revoked token would otherwise
look "safe").

Run with CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN (the staging token) in
the environment. Prints Worker names and HTTP statuses only.
"""

from __future__ import annotations

import json
import os
import re
import sys
import urllib.error
import urllib.request

API = "https://api.cloudflare.com/client/v4"
STAGING_WORKERS = ("two-bot-next-staging", "two-music-staging", "two-music-followups-staging")
PRODUCTION_WORKERS = (
    "two-bot-next-production", "two-music-production", "two-music-followups-production",
    "two-web-next-production", "two-go-links",
)
# An upload without the required metadata part: authorization is checked first,
# so only an unauthorized caller sees 403, and an authorized one cannot deploy.
NEVER_VALID_UPLOAD = (
    b'--b\r\nContent-Disposition: form-data; name="metadata"; filename="m.json"\r\n'
    b"Content-Type: application/json\r\n\r\n{}\r\n--b--\r\n"
)


class Refused(Exception):
    pass


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def _status(request: urllib.request.Request) -> int:
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect)
    try:
        with opener.open(request, timeout=30) as response:
            return response.status
    except urllib.error.HTTPError as error:
        error.close()
        return error.code
    except (OSError, ValueError) as error:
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

    Reported for the record and never a failure, so a scoped-down future token
    shows up as a 403 here.
    """
    request = urllib.request.Request(
        f"{API}/accounts/{account}/containers/applications",
        headers={"Authorization": f"Bearer {token}", "Cache-Control": "no-cache"},
    )
    return _status(request)


def check(account: str, token: str, status=None) -> list[str]:
    """Failures, empty when the token is confined to the staging Workers."""
    status = status or probe
    failures = []
    for name in STAGING_WORKERS:
        if status(account, token, name, False) != 200:
            failures.append(f"{name}: the token cannot read its own staging Worker")
    for name in PRODUCTION_WORKERS:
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
    try:
        failures = check(account, token)
        containers = containers_read_status(account, token)
    except Refused as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    report = {
        "staging": list(STAGING_WORKERS), "production_denied": list(PRODUCTION_WORKERS), "failures": failures,
        "residual_containers_applications_read": containers,
    }
    print(json.dumps(report, sort_keys=True))
    for failure in failures:
        print(f"::error::{failure}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
