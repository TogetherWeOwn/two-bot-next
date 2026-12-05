#!/usr/bin/env python3
"""Prepare the shared cutoff and cursor for the protected Statbot history page."""

import argparse
import json
import re
from datetime import datetime, timedelta, timezone

DISCORD_EPOCH = datetime(2015, 1, 1, tzinfo=timezone.utc)
TIMESTAMP_SHIFT = 22
MAX_SNOWFLAKE = (1 << 64) - 1
# The protected runner accepts canonical 16- to 20-digit snowflakes.
MIN_PROTECTED_SNOWFLAKE = 10**15
# Accept finer timestamp formats only when their sub-millisecond digits are zero.
UTC_INSTANT = (
    r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]{1,3}0{0,6})?(?:Z|\+00:00)"
)
EVIDENCE_REF = r"[A-Za-z0-9][A-Za-z0-9._/-]{0,127}"


def cutoff_receipt(capture_start_utc, source_evidence_ref, checkpoint):
    if not re.fullmatch(UTC_INSTANT, capture_start_utc):
        raise ValueError("capture start must be an explicit UTC instant aligned to a millisecond")
    try:
        instant = datetime.fromisoformat(capture_start_utc.replace("Z", "+00:00"))
    except ValueError:
        raise ValueError("capture start is not a valid calendar instant") from None

    elapsed = instant - DISCORD_EPOCH
    cutoff_ms = elapsed // timedelta(milliseconds=1)
    # Zero every worker, process and sequence bit. Discord's exclusive `before`
    # then excludes the entire capture-start millisecond.
    before = cutoff_ms << TIMESTAMP_SHIFT
    if not MIN_PROTECTED_SNOWFLAKE <= before <= MAX_SNOWFLAKE:
        raise ValueError("capture start is outside the protected Discord snowflake range")

    if not re.fullmatch(EVIDENCE_REF, source_evidence_ref):
        raise ValueError("source evidence reference must be a short record identifier")
    if checkpoint != "start":
        if not re.fullmatch(r"[1-9][0-9]{15,19}", checkpoint):
            raise ValueError("checkpoint must be start or a protected Discord snowflake")
        checkpoint_id = int(checkpoint)
        if checkpoint_id > MAX_SNOWFLAKE:
            raise ValueError("checkpoint is outside the protected Discord snowflake range")
        if checkpoint_id >= before:
            raise ValueError("checkpoint must be strictly below the capture cutoff")

    round_trip = DISCORD_EPOCH + timedelta(milliseconds=before >> TIMESTAMP_SHIFT)
    before_snowflake = str(before)
    dispatch_bounds = {"before": before_snowflake, "cursor": checkpoint}
    return {
        "capture_start_utc": capture_start_utc,
        "source_evidence_ref": source_evidence_ref,
        "before_snowflake": before_snowflake,
        "round_trip_utc": round_trip.isoformat(timespec="milliseconds").replace("+00:00", "Z"),
        "preview": {"mode": "dry-run", **dispatch_bounds},
        "apply": {"mode": "apply", **dispatch_bounds},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--capture-start-utc", required=True, help="Recorded ISO 8601 UTC instant (Z or +00:00)")
    parser.add_argument("--source-evidence-ref", required=True, help="Identifier of the approved capture evidence")
    parser.add_argument("--checkpoint", required=True, help="start if no checkpoint exists, otherwise the exact stored ID")
    args = parser.parse_args()
    try:
        receipt = cutoff_receipt(args.capture_start_utc, args.source_evidence_ref, args.checkpoint)
    except ValueError as exc:
        parser.error(str(exc))
    print(json.dumps(receipt, indent=2))


if __name__ == "__main__":
    main()
