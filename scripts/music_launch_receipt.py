#!/usr/bin/env python3
"""Build a Music telemetry receipt from saved deployment and settings evidence."""

import argparse
import json
import re
import sys
from pathlib import Path

from script_intake import decode_json, read_with_overflow


VERSION = r"[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}"
SHA = r"[a-f0-9]{40}"
MAX_SETTINGS_BYTES = 65536
PUBLIC = "two-music-production"
RELAY = "two-music-followups-production"
PROOF_LINES = {
    "Deploy": (RELAY, re.compile(rf"production Discord delivery serves ({VERSION}) tagged ({SHA}) with telemetry disabled")),
    "Verify the served version": (PUBLIC, re.compile(rf"production serves ({VERSION}) tagged ({SHA})")),
}
PUBLIC_SETTINGS = {
    "enabled": True,
    "redact_query_string": True,
    "head_sampling_rate": 1,
    "logs": {"enabled": True, "invocation_logs": True, "head_sampling_rate": 1},
    "traces": {"enabled": True, "head_sampling_rate": 0.1},
}


class InvalidEvidence(ValueError):
    pass


def load_versions(job_log, sha):
    versions = {}
    for line in job_log:
        parts = line.rstrip("\r\n").split("\t", 2)
        if len(parts) != 3 or parts[0] != "music production" or parts[1] not in PROOF_LINES:
            continue
        worker, pattern = PROOF_LINES[parts[1]]
        _, _, message = parts[2].partition(" ")  # gh prefixes log messages with an ISO timestamp.
        match = pattern.fullmatch(message)
        if match is None:
            continue
        version, tag = match.groups()
        if worker in versions or tag != sha:
            raise InvalidEvidence("duplicate deploy proof or unexpected source SHA")
        versions[worker] = version
    if len(versions) != 2 or versions[PUBLIC] == versions[RELAY]:
        raise InvalidEvidence("expected distinct serving versions and a verified relay telemetry-off line")
    return versions


def project_settings(readback, expected):
    """Keep the deployed settings needed for the receipt and refuse drift."""
    if not isinstance(readback, dict):
        raise InvalidEvidence("public Worker observability readback is missing or malformed")
    projected = {}
    for key, value in expected.items():
        actual = readback.get(key)
        if isinstance(value, dict):
            actual = project_settings(actual, value)
        elif actual != value or isinstance(actual, bool) != isinstance(value, bool):
            raise InvalidEvidence("public Worker observability readback differs from launch settings")
        projected[key] = actual
    return projected


def correlation_fields(card_ref):
    if card_ref is not None and not re.fullmatch(r"[0-9A-HJKMNP-TV-Z]{26}", card_ref):
        raise InvalidEvidence("card reference must be the 26-character Ref value")
    ray = re.fullmatch(r"RAY0000000([A-F0-9]{16})", card_ref or "")
    return {
        "card_ref": card_ref,
        "response_header": "x-request-id",
        "log_event": "music_interaction_refused",
        "log_request_id": card_ref,
        "followup_failure_event": "music_followup_failed",
        "ray_id_for_trace_lookup": ray[1].lower() if ray else None,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run-id", required=True, help="protected Music production workflow run ID")
    parser.add_argument("--job-id", required=True, help="successful music production job ID from that run")
    parser.add_argument("--sha", required=True, help="Music source SHA supplied to the workflow")
    parser.add_argument("--public-settings", required=True, type=Path, help="sanitized public Worker observability JSON")
    parser.add_argument("--card-ref", help="request_id of the card refusal's log entry, if collected")
    args = parser.parse_args(argv)
    try:
        if not re.fullmatch(SHA, args.sha) or any(
            not re.fullmatch(r"[1-9][0-9]{0,19}", value) for value in (args.run_id, args.job_id)
        ):
            raise InvalidEvidence("expected a full source SHA and numeric Actions run and job IDs")
        versions = load_versions(sys.stdin, args.sha)
        with args.public_settings.open("rb") as settings:
            raw_settings = read_with_overflow(settings, MAX_SETTINGS_BYTES)
        if len(raw_settings) > MAX_SETTINGS_BYTES:
            raise InvalidEvidence("public Worker observability readback exceeds the size limit")
        public_settings = project_settings(decode_json(raw_settings.decode("utf-8")), PUBLIC_SETTINGS)
        correlation = correlation_fields(args.card_ref)
    except InvalidEvidence as error:
        print(f"Music receipt refused: {error}", file=sys.stderr)
        return 1
    except (OSError, ValueError, RecursionError):
        print("Music receipt refused: evidence could not be read", file=sys.stderr)
        return 1

    print(json.dumps({
        "deploy_job": f"https://github.com/TogetherWeOwn/two-bot-next/actions/runs/{args.run_id}/job/{args.job_id}",
        "source_sha": args.sha,
        "public_worker": {"name": PUBLIC, "version_id": versions[PUBLIC], "observability": public_settings},
        "private_relay": {"name": RELAY, "version_id": versions[RELAY], "telemetry_readback": "disabled"},
        "card_correlation_fields": correlation,
    }, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
