#!/usr/bin/env python3
"""Read both production metrics views once and print only the time, the revision and a verdict per view.

The Worker answers 200 even when it decoded invalid bytes, so each page is parsed.
Logs of this repository are public. Nothing the server sent is printed except the checked build identity.
"""
from datetime import datetime, timezone
import http.client
import math
import os
import re
import sys
import urllib.error
import urllib.request

from build_identity import is_build_id_shape, is_build_revision_shape
from production_ownership_status import PRODUCTION_URL
from script_intake import METRICS_BODY_BYTES, decode_json, no_redirect_opener, read_with_overflow

USER_AGENT = "two-bot-next-production-metrics-readback/1.0"
TIMEOUT_SECONDS = 10
MIN_TOKEN_LENGTH = 32

# The families named here appear in one view only. The default view also has a `two_bot_event_store_` gauge,
# so that prefix alone does not show which view answered.
VIEWS = {
    "default": ("/ops/metrics", {
        "two_bot_build_info": "gauge",
        "two_bot_gateway_events_total": "counter",
        "two_bot_event_store_consumer_lag_seconds": "gauge",
    }),
    "event-store": ("/ops/metrics?view=event-store", {
        "two_bot_event_store_capture_enabled": "gauge",
        "two_bot_event_store_table_bytes": "gauge",
        "two_bot_event_store_rows_estimate": "gauge",
    }),
}

NAME = r"[a-zA-Z_:][a-zA-Z0-9_:]*"
LABEL = r'[a-zA-Z_][a-zA-Z0-9_]*="(?:[^"\\]|\\[\\"n])*"'
NUMBER = r"[+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?|NaN|[+-]?Inf"
SAMPLE = re.compile(rf"({NAME})(?:\{{(?:{LABEL}(?:,{LABEL})*)?\}})? ({NUMBER})")
TYPE = re.compile(rf"# TYPE ({NAME}) (counter|gauge|histogram|summary|untyped)")
HELP = re.compile(rf"# HELP {NAME} .*")


class Refused(Exception):
    """Carries a fixed word, never a value that was read."""


def require(condition, word):
    if not condition:
        raise Refused(word)


def get(path, headers=None):
    request = urllib.request.Request(PRODUCTION_URL + path, headers={"User-Agent": USER_AGENT, **(headers or {})})
    try:
        with no_redirect_opener(use_proxy=False).open(request, timeout=TIMEOUT_SECONDS) as response:
            status, body = response.status, read_with_overflow(response, METRICS_BODY_BYTES)
            missing = response.length  # None without a declared length. A bounded read does not raise on an early close.
    except urllib.error.HTTPError as error:
        error.close()
        raise Refused("redirect_refused" if 300 <= error.code < 400 else f"http_{error.code}") from None
    except (OSError, http.client.HTTPException):
        raise Refused("read_failed") from None
    require(status == 200, f"http_{status}")
    require(len(body) <= METRICS_BODY_BYTES, "body_over_cap")
    require(not missing, "incomplete_body")
    return body


def serving_build():
    try:
        report = decode_json(get("/readyz"))
        build = report["build_revision"], report["build_id"]
    except (KeyError, TypeError, ValueError, RecursionError):
        raise Refused("build_identity_unreadable") from None
    require(is_build_revision_shape(build[0]) and is_build_id_shape(build[1]), "build_identity_unreadable")
    return build


def check_page(body, families):
    try:
        text = body.decode("utf-8")
    except UnicodeDecodeError:
        raise Refused("not_utf8") from None
    require("\ufffd" not in text, "replacement_character")
    types, numeric = {}, set()
    for line in text.split("\n"):
        if declared := TYPE.fullmatch(line):
            types[declared[1]] = declared[2]
        elif sample := SAMPLE.fullmatch(line):
            if math.isfinite(float(sample[2])):
                numeric.add(sample[1])
        else:
            require(not line or HELP.fullmatch(line), "malformed_line")
    require(all(types.get(name) == kind for name, kind in families.items()), "expected_type_missing")
    require(families.keys() <= numeric, "expected_sample_missing")


def verdict(path, families, token):
    try:
        check_page(get(path, {"Authorization": f"Bearer {token}"}), families)
    except Refused as refusal:
        return f"FAIL ({refusal})"
    return "PASS"


def readback(token):
    require(len(token) >= MIN_TOKEN_LENGTH and token.isascii() and token.isprintable(), "token_missing_or_malformed")
    build = serving_build()
    verdicts = {view: verdict(path, families, token) for view, (path, families) in VIEWS.items()}
    now = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    for view, outcome in verdicts.items():
        print(f"{now} revision={build[0]} build={build[1]} view={view} {outcome}")
    require(serving_build() == build, "build_changed_during_read")
    return set(verdicts.values()) == {"PASS"}


def main(env):
    try:
        return 0 if readback(env.get("PRODUCTION_METRICS_SCRAPE_TOKEN", "")) else 1
    except Refused as refusal:
        word = str(refusal)
    except Exception:
        word = "internal_error"
    print(f"production metrics readback: refused ({word})")
    return 1


if __name__ == "__main__":
    sys.exit(main(os.environ))
