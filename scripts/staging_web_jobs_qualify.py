"""Qualify the dedicated Web Jobs receiver on staging inside a staging window.

Signs requests exactly as the two-web-next jobs Worker does (key id
``web-jobs-staging-v1``, ``sha256=`` HMAC over the canonical POST string, the
64-hex secret used as-is) and checks four answers from the staging Worker:

1. a request signed with a different secret refuses ``unauthorized``;
2. a correctly signed cancel of an unmapped event refuses
   ``action_not_allowed`` before any claim or Discord call;
3. a correctly signed ``event.upsert`` of a run-scoped staging event succeeds;
4. the same nonce sent again refuses ``replayed``.

Usage (the workflow runs it inside its staging-use window):

  TWO_WEB_JOBS_SECRET=<64 hex> RUN_ID=<run id> \
    python3 scripts/staging_web_jobs_qualify.py --output staging-web-jobs-qualify-<run id>.json

The secret comes from the environment only and is never printed or written.
The evidence file holds statuses, error codes and request ids only.
"""

import argparse
import datetime
import hashlib
import hmac
import json
import os
import re
import secrets
import sys
import time
import urllib.error
import urllib.request
import uuid

STAGING_ORIGIN = "https://two-bot-next-staging.5150.workers.dev"
ACTIONS_PATH = "/internal/actions"
KEY_ID = "web-jobs-staging-v1"
USER_AGENT = "two-bot-staging-web-jobs-qualify/1"
MAX_ANSWER_BYTES = 64 * 1024
TIMEOUT_SECONDS = 30
SECRET_SHAPE = re.compile(r"[0-9a-f]{64}")
RUN_ID_SHAPE = re.compile(r"[1-9][0-9]{0,19}")


class QualifyError(Exception):
    """A misconfiguration that stops the run before any request."""


def canonical(timestamp, nonce, body):
    digest = hashlib.sha256(body).hexdigest()
    return f"POST\n{ACTIONS_PATH}\n{timestamp}\n{nonce}\n{digest}"


def sign(secret, timestamp, nonce, body):
    mac = hmac.new(secret.encode(), canonical(timestamp, nonce, body).encode(), hashlib.sha256)
    return "sha256=" + mac.hexdigest()


def upsert_body(run_id, now):
    start = (now + datetime.timedelta(days=7)).replace(minute=0, second=0, microsecond=0)
    end = start + datetime.timedelta(hours=1)
    return json.dumps({
        "action": "event.upsert",
        "event_key": f"web-jobs-qualify-{run_id}",
        "name": "Web Jobs qualification",
        "starts_at": start.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "ends_at": end.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "location": "Staging QA",
    }, separators=(",", ":")).encode()


def cancel_body(run_id):
    return json.dumps({"action": "event.cancel", "event_key": f"web-jobs-unmapped-{run_id}"},
                      separators=(",", ":")).encode()


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


_OPENER = urllib.request.build_opener(_NoRedirect)


def post(secret, body, timestamp, nonce, idempotency_key):
    """Send one signed request; return (status, parsed JSON answer or None)."""
    request = urllib.request.Request(STAGING_ORIGIN + ACTIONS_PATH, data=body, method="POST", headers={
        "Content-Type": "application/json",
        "User-Agent": USER_AGENT,
        "Idempotency-Key": idempotency_key,
        "X-TWO-Key-Id": KEY_ID,
        "X-TWO-Timestamp": timestamp,
        "X-TWO-Nonce": nonce,
        "X-TWO-Signature": sign(secret, timestamp, nonce, body),
    })
    try:
        with _OPENER.open(request, timeout=TIMEOUT_SECONDS) as response:
            status, raw = response.status, response.read(MAX_ANSWER_BYTES + 1)
    except urllib.error.HTTPError as error:
        status, raw = error.code, error.read(MAX_ANSWER_BYTES + 1)
    if len(raw) > MAX_ANSWER_BYTES:
        return status, None
    try:
        answer = json.loads(raw)
    except ValueError:
        return status, None
    return status, answer if isinstance(answer, dict) else None


def observe(name, status, answer, want_status, want_code):
    """Project an answer to safe evidence fields and judge it."""
    error = (answer or {}).get("error")
    code = error.get("code") if isinstance(error, dict) else None
    ok = (answer or {}).get("ok")
    if want_code is None:
        passed = status == want_status and ok is True
    else:
        passed = status == want_status and ok is False and code == want_code
    request_id = (answer or {}).get("request_id")
    return {
        "check": name,
        "status": status,
        "code": code if isinstance(code, str) else None,
        "request_id": request_id if isinstance(request_id, str) and len(request_id) <= 64 else None,
        "expected_status": want_status,
        "expected_code": want_code,
        "passed": passed,
    }


def qualify(secret, run_id, send=post, now=None, clock=time.time, nonce=None, idem=None):
    now = now or datetime.datetime.now(datetime.timezone.utc)
    nonce = nonce or (lambda: secrets.token_hex(16))
    idem = idem or (lambda: str(uuid.uuid4()))
    checks = []

    def stamp():
        return str(int(clock()))

    wrong_secret = secrets.token_hex(32)
    status, answer = send(wrong_secret, cancel_body(run_id), stamp(), nonce(), idem())
    checks.append(observe("wrong_secret", status, answer, 401, "unauthorized"))

    status, answer = send(secret, cancel_body(run_id), stamp(), nonce(), idem())
    checks.append(observe("unmapped_cancel", status, answer, 403, "action_not_allowed"))

    body, ts, upsert_nonce, key = upsert_body(run_id, now), stamp(), nonce(), idem()
    status, answer = send(secret, body, ts, upsert_nonce, key)
    checks.append(observe("upsert", status, answer, 200, None))

    status, answer = send(secret, body, ts, upsert_nonce, key)
    checks.append(observe("replay", status, answer, 409, "replayed"))
    return {"schema": "two-bot-staging-web-jobs-qualify.v1", "key_id": KEY_ID, "run_id": run_id,
            "checks": checks, "passed": all(check["passed"] for check in checks)}


def configured(env):
    secret = env.get("TWO_WEB_JOBS_SECRET") or ""
    run_id = env.get("RUN_ID") or ""
    if not SECRET_SHAPE.fullmatch(secret):
        raise QualifyError("TWO_WEB_JOBS_SECRET must be 64 lowercase hex characters")
    if not RUN_ID_SHAPE.fullmatch(run_id):
        raise QualifyError("RUN_ID must be a GitHub run id")
    return secret, run_id


def main(argv=None, env=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--output", required=True)
    args = parser.parse_args(argv)
    try:
        secret, run_id = configured(os.environ if env is None else env)
    except QualifyError as error:
        print(f"staging-web-jobs-qualify: {error}", file=sys.stderr)
        return 2
    report = qualify(secret, run_id)
    text = json.dumps(report, indent=2, sort_keys=True)
    with open(args.output, "w", encoding="utf-8") as handle:
        handle.write(text + "\n")
    print(text)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
