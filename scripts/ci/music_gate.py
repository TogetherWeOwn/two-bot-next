#!/usr/bin/env python3
"""Phase 4c join gate (deploy-music-staging.yml): one JSON line per join on stdin, each
{join, status, at, body} with the Worker's answer raw. Passes (exit 0) only with exactly one
receipt per join 1..N, every receipt measured, >=98% delivered, and zero 4017 and media."""
import json
import sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json

COUNTERS = ("opus_frames_sent", "close_4017", "media_datagrams")
STATUSES = {"000", "200", "401", "404", "409", "502", "503"}


def count(value) -> bool:
    return type(value) is int and value >= 0


def strict(text) -> dict | None:
    """One JSON object, duplicate keys and non-finite numbers refused."""
    try:
        value = decode_json(text) if isinstance(text, str) else None
    except (ValueError, RecursionError):  # past the nesting limit is unmeasured, not a crash
        return None
    return value if isinstance(value, dict) else None


def receipt(line: dict) -> dict | None:
    """The container's receipt inside the Worker's {receipt, stop_confirmed} answer, only if every
    field it always sends has its exact type and the stop was confirmed."""
    # Only the Worker's 200 or 503 carries a receipt; a body of at most 4 KiB, as curl bounds it.
    raw = line.get("body")
    if line.get("status") not in ("200", "503") or not isinstance(raw, str) or len(raw.encode()) > 4096:
        return None
    answer = strict(raw)
    body = strict(answer.get("receipt")) if answer and answer.get("stop_confirmed") is True else None
    if body is None or type(body.get("self_deaf")) is not bool or not all(count(body.get(k)) for k in COUNTERS):
        return None
    return body


def verdict(lines: list, joins: int) -> dict:
    ids = [line.get("join") for line in lines]
    measured = [(line, r) for line in lines if (r := receipt(line)) is not None]
    out = {"joins": joins, "attempts": len(lines), "unmeasured": len(lines) - len(measured),
           "every_join_once": all(type(i) is int for i in ids) and sorted(ids) == list(range(1, joins + 1)),
           "delivered": sum(line.get("status") == "200" and r["self_deaf"] and r["opus_frames_sent"] > 0 for line, r in measured),
           "close_4017": sum(r["close_4017"] for _, r in measured), "media_datagrams": sum(r["media_datagrams"] for _, r in measured)}
    # Typed evidence per join; the raw bodies stay out of the log and summary.
    out["receipts"] = [{"join": line.get("join") if type(line.get("join")) is int else None,
                        "status": line.get("status") if line.get("status") in STATUSES else None,
                        **({k: r[k] for k in ("self_deaf", *COUNTERS)} if (r := receipt(line)) else {"measured": False})}
                       for line in lines]
    out["pass"] = (out["every_join_once"] and out["delivered"] * 50 >= joins * 49 and out["unmeasured"] == 0
                   and out["close_4017"] == 0 and out["media_datagrams"] == 0)
    return out


if __name__ == "__main__":
    joins = int(sys.argv[1]) if len(sys.argv) == 2 and sys.argv[1].isdigit() else 0
    if not 1 <= joins <= 50:
        sys.exit("joins must be 1 to 50")
    lines = [decode_json(line) for line in sys.stdin if line.strip()]
    summary = verdict([line if isinstance(line, dict) else {} for line in lines], joins)
    print(json.dumps(summary))
    sys.exit(0 if summary["pass"] else 1)
