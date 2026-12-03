#!/usr/bin/env python3
"""Phase 4c join gate for deploy-music-staging.yml: every join recorded and measured,
at least 98% delivered, zero close 4017 and zero inbound media.

Reads one JSON receipt per line on stdin, prints the summary and exits 0 only on a pass.
"""

import json
import sys


def count(value) -> bool:
    return type(value) is int and value >= 0


def verdict(receipts: list[dict], joins: int) -> dict:
    delivered = [r for r in receipts if r.get("status") == "200" and r.get("self_deaf") is True
                 and type(r.get("opus_frames_sent")) is int and r["opus_frames_sent"] > 0]
    unmeasured = [r for r in receipts if not count(r.get("close_4017")) or not count(r.get("media_datagrams"))
                  or r.get("stop_confirmed") is not True]
    summary = {
        "joins": joins, "attempts": len(receipts), "delivered": len(delivered), "unmeasured": len(unmeasured),
        "close_4017": sum(r["close_4017"] for r in receipts if count(r.get("close_4017"))),
        "media_datagrams": sum(r["media_datagrams"] for r in receipts if count(r.get("media_datagrams"))),
    }
    summary["pass"] = (summary["attempts"] == joins and summary["delivered"] * 50 >= joins * 49
                       and summary["unmeasured"] == 0 and summary["close_4017"] == 0 and summary["media_datagrams"] == 0)
    return summary


def main(argv: list[str]) -> int:
    if len(argv) != 1 or not argv[0].isdigit() or not 1 <= int(argv[0]) <= 50:
        print("usage: music_gate.py <joins 1..50> < receipts.jsonl", file=sys.stderr)
        return 2
    receipts = []
    for line in sys.stdin:
        if line.strip():
            receipt = json.loads(line)
            receipts.append(receipt if isinstance(receipt, dict) else {})
    summary = verdict(receipts, int(argv[0]))
    print(json.dumps(summary))
    return 0 if summary["pass"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
