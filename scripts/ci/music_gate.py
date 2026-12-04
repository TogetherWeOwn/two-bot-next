#!/usr/bin/env python3
"""Phase 4c join gate (deploy-music-staging.yml): JSON receipts on stdin, one per line, and the
listener's result file. Passes (exit 0) only if every join is recorded and measured, >=98% are
delivered, the player's close 4017 and inbound media are 0, and the DAVE listener the player keyed
with stayed to the end without a 4017 and received media."""
import json
import sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json


def count(value) -> bool:
    return type(value) is int and value >= 0


def verdict(receipts: list, joins: int, listener: dict) -> dict:
    measured = [r for r in receipts if count(r.get("close_4017")) and count(r.get("media_datagrams"))
                and r.get("stop_confirmed") is True]
    out = {"joins": joins, "attempts": len(receipts), "unmeasured": len(receipts) - len(measured),
           "delivered": sum(r.get("status") == "200" and r.get("self_deaf") is True
                            and count(r.get("opus_frames_sent")) and r["opus_frames_sent"] > 0 for r in receipts),
           "close_4017": sum(r["close_4017"] for r in measured), "media_datagrams": sum(r["media_datagrams"] for r in measured)}
    out["listener"] = {key: listener.get(key) for key in ("ok", "failure", "media_datagrams", "close_4017")}
    heard = (listener.get("ok") is True and type(listener.get("close_4017")) is int and listener["close_4017"] == 0
             and count(listener.get("media_datagrams")) and listener["media_datagrams"] > 0)
    out["pass"] = (out["attempts"] == joins and out["delivered"] * 50 >= joins * 49 and out["unmeasured"] == 0
                   and out["close_4017"] == 0 and out["media_datagrams"] == 0 and heard)
    return out


if __name__ == "__main__":
    receipts = [decode_json(line) for line in sys.stdin if line.strip()]
    lines = [line for line in Path(sys.argv[2]).read_text().splitlines() if line.strip()]
    result = decode_json(lines[-1]) if lines else None
    listener = result.get("listener") if isinstance(result, dict) else None
    summary = verdict([r if isinstance(r, dict) else {} for r in receipts], int(sys.argv[1]),
                      listener if isinstance(listener, dict) else {})
    print(json.dumps(summary))
    sys.exit(0 if summary["pass"] else 1)
