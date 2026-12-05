#!/usr/bin/env python3
"""Phase 4c join gate (deploy-music-staging.yml): one JSON line per join on stdin, each
{join, status, at, body} with the Worker's answer raw, and the DAVE listener's result file.
Passes (exit 0) only with exactly one receipt per join 1..N, every receipt measured, >=98%
sent and heard on the same joins, zero 4017 and player ingress, and a listener that
stayed without a 4017."""
import json
import re
import sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json

COUNTERS = ("opus_frames_sent", "close_4017", "media_datagrams")
STATUSES = {"000", "200", "401", "404", "409", "502", "503"}
LISTENER_LIMIT = 1024
MAX_LATENCY_MS = (1 << 64) - 1


def count(value) -> bool:
    return type(value) is int and value >= 0


def valid_ssrc(value) -> bool:
    return type(value) is int and 0 < value <= 0xFFFFFFFF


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
    ssrc = body.get("ssrc")
    if "ssrc" not in body or (ssrc is not None or body["opus_frames_sent"] > 0) and not valid_ssrc(ssrc):
        return None
    latency = body.get("start_to_audio_ms")
    if "start_to_audio_ms" not in body or (
        not (count(latency) and latency <= MAX_LATENCY_MS)
        if body["opus_frames_sent"] > 0 else latency is not None
    ):
        return None
    return body


def heard(value: dict, joins: int) -> tuple[dict, set[int] | None]:
    """One bounded result. Its SSRCs stay private to the join matcher."""
    ssrcs = value.get("heard_ssrcs")
    total = value.get("joins_heard")
    if (not count(total) or not isinstance(ssrcs, list) or not len(ssrcs) == total <= joins
            or not all(valid_ssrc(ssrc) for ssrc in ssrcs) or len(set(ssrcs)) != total):
        ssrcs = None
    closes = value.get("close_4017")
    return ({"ok": value.get("ok") if type(value.get("ok")) is bool else None,
             "close_4017": closes if count(closes) else None,
             "joins_heard": total if ssrcs is not None else None},
            set(ssrcs) if ssrcs is not None else None)


def verdict(lines: list, joins: int, listener: dict, heard_ssrcs: set[int] | None) -> dict:
    ids = [line.get("join") for line in lines]
    measured = [(line, r) for line in lines if (r := receipt(line)) is not None]
    player_ssrcs = [r["ssrc"] for _, r in measured if r["ssrc"] is not None]
    known = set(player_ssrcs)
    delivered = [r["ssrc"] for line, r in measured
                 if line.get("status") == "200" and r["self_deaf"] and r["opus_frames_sent"] > 0]
    matched = None
    if heard_ssrcs is not None and len(known) == len(player_ssrcs) and heard_ssrcs <= known:
        matched = len(set(delivered) & heard_ssrcs)
    samples = sorted(r["start_to_audio_ms"] for _, r in measured if r["start_to_audio_ms"] is not None)
    def percentile(rank: int) -> int | None:
        return samples[(rank * len(samples) - 1) // 100] if samples else None

    out = {"joins": joins, "attempts": len(lines), "unmeasured": len(lines) - len(measured),
           "every_join_once": all(type(i) is int for i in ids) and sorted(ids) == list(range(1, joins + 1)),
           "delivered": len(delivered), "delivered_and_heard": matched,
           "close_4017": sum(r["close_4017"] for _, r in measured), "media_datagrams": sum(r["media_datagrams"] for _, r in measured),
           "start_to_audio": {"samples": len(samples), "failures": len(measured) - len(samples),
                              "p50_ms": percentile(50), "p95_ms": percentile(95)}}
    # Typed evidence per join; the raw bodies stay out of the log and summary.
    out["receipts"] = [{"join": line.get("join") if type(line.get("join")) is int else None,
                        "status": line.get("status") if line.get("status") in STATUSES else None,
                        **({k: r[k] for k in ("self_deaf", *COUNTERS, "start_to_audio_ms")}
                           if (r := receipt(line)) else {"measured": False})}
                       for line in lines]
    out["listener"] = listener
    stayed = listener["ok"] is True and listener["close_4017"] == 0
    out["pass"] = (out["every_join_once"] and out["unmeasured"] == 0
                   and out["close_4017"] == 0 and out["media_datagrams"] == 0
                   and stayed and matched is not None and matched * 50 >= joins * 49)
    return out


def read_listener(file: str) -> dict:
    try:
        with Path(file).open("rb") as source:
            data = source.read(LISTENER_LIMIT + 1)
        line = strict(data.decode("utf-8")) if len(data) <= LISTENER_LIMIT else None
    except (OSError, UnicodeDecodeError):
        return {}
    value = line.get("listener") if line else None
    return value if isinstance(value, dict) else {}


def played_fixture(value: dict | None) -> bool:
    return (value is not None and value["self_deaf"] and value["opus_frames_sent"] > 0
            and value["close_4017"] == 0 and value["media_datagrams"] == 0)


def saturation_receivers(sessions: list, receipts: list, listeners: list[tuple[str, dict]]) -> list[dict]:
    results = []
    rooms = [room for room, _ in listeners]
    distinct_rooms = len(set(rooms)) == 2 and all(re.fullmatch(r"[1-9][0-9]{16,19}", room) for room in rooms)
    for slot, ((room, value), session, sent) in enumerate(zip(listeners, sessions, receipts), 1):
        listener, sources = heard(value, 1)
        datagrams = value.get("media_datagrams")
        matched = (distinct_rooms and session.get("room") == room and session.get("identity") == slot
                   and sent is not None and played_fixture(sent) and sources == {sent["ssrc"]} and listener["ok"] is True
                   and listener["close_4017"] == 0 and count(datagrams) and datagrams > 0)
        results.append({"room": room, "player_slot": slot,
                        "media_datagrams": datagrams if count(datagrams) else None,
                        "close_4017": listener["close_4017"], "matched": matched})
    return results


def saturation(status: str, raw: str, listeners: list[tuple[str, dict]] | None = None) -> dict:
    answer = strict(raw) or {}
    sessions = answer.get("sessions")
    if not isinstance(sessions, list) or len(sessions) != 4 or not all(isinstance(s, dict) for s in sessions):
        sessions = []
    identities = [s.get("identity") for s in sessions]
    epochs = [s.get("epoch") for s in sessions]
    reused = (len(sessions) == 4 and all(count(i) for i in identities) and sorted(identities[:3]) == [1, 2, 3]
              and identities[3] == identities[0] and all(count(e) and e > 0 for e in epochs) and epochs[3] > epochs[0])
    receipts = [receipt({"status": "200", "body": json.dumps({"receipt": s.get("receipt"), "stop_confirmed": True})})
                for s in sessions]
    played = sum(map(played_fixture, receipts))
    refused = answer.get("fourth_refused") is True
    exited = answer.get("exit_confirmed") is True
    passed = status == "200" and refused and exited and reused
    result = {"fourth_refused": refused, "exit_confirmed": exited, "slot_reassigned": reused,
              "sessions_played": played, "pass": passed and played == 4}
    if listeners is not None:
        receivers = saturation_receivers(sessions, receipts, listeners)
        matched = sum(result["matched"] for result in receivers)
        result.update(receive_scope=2, listeners=receivers, listeners_matched=matched)
        result["pass"] = passed and played == 2 and matched == 2
    return result


if __name__ == "__main__":
    if len(sys.argv) in (3, 7) and sys.argv[1] == "saturation":
        data = sys.stdin.buffer.read(8193)
        try:
            raw = data.decode("utf-8") if len(data) <= 8192 else ""
        except UnicodeDecodeError:
            raw = ""
        listeners = [(room, read_listener(file)) for room, file in zip(sys.argv[3::2], sys.argv[4::2])]
        report = saturation(sys.argv[2], raw, listeners or None)
        print(json.dumps(report))
        sys.exit(0 if report["pass"] else 1)
    joins = int(sys.argv[1]) if len(sys.argv) == 3 and sys.argv[1].isdigit() else 0
    if not 1 <= joins <= 50:
        sys.exit("joins must be 1 to 50")
    lines = [decode_json(line) for line in sys.stdin if line.strip()]
    listener = read_listener(sys.argv[2])
    summary = verdict([line if isinstance(line, dict) else {} for line in lines], joins, *heard(listener, joins))
    print(json.dumps(summary))
    sys.exit(0 if summary["pass"] else 1)
