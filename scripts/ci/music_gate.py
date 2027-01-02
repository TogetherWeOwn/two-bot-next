#!/usr/bin/env python3
import json
import re
import sys
from pathlib import Path
from typing import cast
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json

COUNTERS = ("opus_frames_sent", "close_4017", "media_datagrams")
STATUSES = {"000", "200", "401", "404", "409", "502", "503"}
LISTENER_LIMIT = 1024
MAX_LATENCY_MS = (1 << 64) - 1
MAX_SOAK_SECONDS = 900
GAP_MS = [21, 25, 30, 40, 60, 100, 250]


def count(value) -> bool:
    return type(value) is int and value >= 0


def numbers(value):
    if type(value) in (int, float) or isinstance(value, list) and all(type(n) in (int, float) for n in value):
        return value
    if isinstance(value, dict):
        return {k: n for k, v in value.items() if (n := numbers(v)) is not None}
    return None


def gaps(hist) -> dict | None:
    if not isinstance(hist, dict) or hist.get("le_ms") != GAP_MS or not count(hist.get("max_us")) or hist["max_us"] > 10**12:
        return None
    n = hist.get("n")
    if not isinstance(n, list) or len(n) != len(GAP_MS) + 1 or not all(count(c) for c in n):
        return None
    total, seen, p99 = sum(n), 0, None
    for bound, c in zip([*GAP_MS, hist["max_us"] / 1000], n):
        seen += c
        if total and p99 is None and seen * 100 >= total * 99:
            p99 = bound
    return {"gaps": total, "over_40": sum(n[4:]), "over_100": sum(n[6:]), "over_250": n[7],
            "max_ms": hist["max_us"] / 1000, "p99_ms": p99}


def sender_soak(cadence, seconds: int) -> dict:
    counters = cadence.get("counters") if isinstance(cadence, dict) else None
    gap = gaps(cadence.get("gap")) if isinstance(cadence, dict) else None
    keys = ("frames_sent", "frames_expected", "underruns")
    if gap is None or not isinstance(counters, dict) or not all(count(counters.get(k)) for k in keys):
        return {"ok": False}
    sent, wanted = counters["frames_sent"], seconds * 50
    ok = (gap["over_40"] == 0 and gap["p99_ms"] is not None and gap["p99_ms"] <= 25 and counters["underruns"] == 0
          and sent * 100 >= wanted * 99 and sent * 100 >= counters["frames_expected"] * 99)
    return {**gap, **{k: counters[k] for k in keys}, "frames_wanted": wanted, "ok": ok}


def listener_soak(listener: dict, sent: int) -> bool:
    arrival, heard = listener.get("arrival"), listener.get("media_datagrams")
    return (arrival is not None and arrival["gaps"] > 0 and arrival["over_250"] == 0
            and arrival["over_100"] * 200 < arrival["gaps"] and heard is not None and heard * 100 >= sent * 98)


def valid_ssrc(value) -> bool:
    return type(value) is int and 0 < value <= 0xFFFFFFFF


def strict(text) -> dict | None:
    try:
        value = decode_json(text) if isinstance(text, str) else None
    except (ValueError, RecursionError):
        return None
    return value if isinstance(value, dict) else None


def unmeasured(line: dict) -> dict:
    raw = line.get("body")
    answer = strict(raw) if isinstance(raw, str) and len(raw.encode()) <= 4096 else None
    body = strict(answer.get("receipt")) if answer else None
    failure = body.get("failure") if body else None
    return {"measured": False,
            **({"failure": failure} if isinstance(failure, str) and failure.isalpha() and failure.isascii() and len(failure) <= 24 else {}),
            **({"cadence": numbers(body.get("cadence"))} if body and isinstance(body.get("cadence"), dict) else {})}


def receipt(line: dict) -> dict | None:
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


def heard(text: str, joins: int) -> tuple[dict, set[int] | None]:
    line = strict(text)
    value = line.get("listener") if line else None
    value = value if isinstance(value, dict) else {}
    ssrcs = value.get("heard_ssrcs")
    total = value.get("joins_heard")
    if (not count(total) or not isinstance(ssrcs, list) or not len(ssrcs) == total <= joins
            or not all(valid_ssrc(ssrc) for ssrc in ssrcs) or len(set(ssrcs)) != total):
        ssrcs = None
    closes, media = value.get("close_4017"), value.get("media_datagrams")
    return ({"ok": value.get("ok") if type(value.get("ok")) is bool else None,
             "close_4017": closes if count(closes) else None,
             "media_datagrams": media if count(media) else None,
             "arrival": gaps(value.get("arrival")),
             "joins_heard": total if ssrcs is not None else None},
            set(ssrcs) if ssrcs is not None else None)


def verdict(lines: list, joins: int, listener: dict, heard_ssrcs: set[int] | None, soak: int = 0) -> dict:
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
    out["receipts"] = [{"join": line.get("join") if type(line.get("join")) is int else None,
                        "status": line.get("status") if line.get("status") in STATUSES else None,
                        **({**{k: r[k] for k in ("self_deaf", *COUNTERS, "start_to_audio_ms")}, "cadence": numbers(r.get("cadence"))}
                           if (r := receipt(line)) else unmeasured(line))}
                       for line in lines]
    out["listener"] = listener
    stayed = listener["ok"] is True and listener["close_4017"] == 0
    out["pass"] = (out["every_join_once"] and out["unmeasured"] == 0
                   and out["close_4017"] == 0 and out["media_datagrams"] == 0
                   and stayed and matched is not None and matched * 50 >= joins * 49)
    if soak:
        cadence = measured[0][1].get("cadence") if len(measured) == 1 else None
        sender = sender_soak(cadence, soak)
        sent = sender.get("frames_sent", 0)
        out["soak"] = {"seconds": soak, "sender": sender, "listener_ok": listener_soak(listener, sent)}
        out["pass"] = out["pass"] and sender["ok"] and out["soak"]["listener_ok"]
    return out


def read_listener(file: str) -> str:
    try:
        with Path(file).open("rb") as source:
            data = source.read(LISTENER_LIMIT + 1)
        return data.decode("utf-8") if len(data) <= LISTENER_LIMIT else ""
    except (OSError, UnicodeDecodeError):
        return ""


def played_fixture(value: dict[str, object] | None) -> bool:
    if value is None:
        return False
    frames = value["opus_frames_sent"]
    return (value["self_deaf"] is True and isinstance(frames, int) and frames > 0
            and value["close_4017"] == 0 and value["media_datagrams"] == 0)


def saturation_receivers(
    sessions: list[dict[str, object]],
    receipts: list[dict[str, object] | None],
    listeners: list[tuple[str, str]],
) -> list[dict[str, object]]:
    results: list[dict[str, object]] = []
    rooms = [room for room, _ in listeners]
    distinct_rooms = len(set(rooms)) == 2 and all(re.fullmatch(r"[1-9][0-9]{16,19}", room) for room in rooms)
    for slot, ((room, text), session, sent) in enumerate(zip(listeners, sessions, receipts), 1):
        listener, sources = cast(tuple[dict[str, object], set[int] | None], heard(text, 1))
        media = listener["media_datagrams"]
        sent_ok = sent is not None and played_fixture(sent) and sources == {sent["ssrc"]}
        matched = (distinct_rooms and session.get("room") == room and session.get("identity") == slot
                   and sent_ok and listener["ok"] is True
                   and listener["close_4017"] == 0 and isinstance(media, int) and media > 0)
        results.append({"room": room, "player_slot": slot, "media_datagrams": media,
                        "close_4017": listener["close_4017"], "matched": matched})
    return results


def saturation(status: str, raw: str, listeners: list[tuple[str, str]] | None = None) -> dict[str, object]:
    answer = cast(dict[str, object], strict(raw) or {})
    raw_sessions = answer.get("sessions")
    sessions: list[dict[str, object]] = []
    if isinstance(raw_sessions, list):
        items = cast(list[object], raw_sessions)
        if len(items) == 4 and all(isinstance(s, dict) for s in items):
            sessions = [cast(dict[str, object], s) for s in items]
    identities: list[object] = [s.get("identity") for s in sessions]
    epochs: list[object] = [s.get("epoch") for s in sessions]
    reused = (len(sessions) == 4 and all(count(i) for i in identities) and sorted(cast(list[int], identities[:3])) == [1, 2, 3]
              and identities[3] == identities[0] and all(count(e) and cast(int, e) > 0 for e in epochs)
              and cast(int, epochs[3]) > cast(int, epochs[0]))
    receipts: list[dict[str, object] | None] = [
        cast(dict[str, object] | None, receipt({"status": "200", "body": json.dumps({"receipt": s.get("receipt"), "stop_confirmed": True})}))
        for s in sessions
    ]
    played = sum(map(played_fixture, receipts))
    refused = answer.get("fourth_refused") is True
    exited = answer.get("exit_confirmed") is True
    passed = status == "200" and refused and exited and reused
    result: dict[str, object] = {"fourth_refused": refused, "exit_confirmed": exited, "slot_reassigned": reused,
                                 "sessions_played": played, "pass": passed and played == 4}
    if listeners is not None:
        receivers = saturation_receivers(sessions, receipts, listeners)
        matched = sum(receiver["matched"] is True for receiver in receivers)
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
    joins = int(sys.argv[1]) if len(sys.argv) in (3, 4) and sys.argv[1].isdigit() else 0
    if not 1 <= joins <= 50:
        sys.exit("joins must be 1 to 50")
    soak = int(sys.argv[3]) if len(sys.argv) == 4 and sys.argv[3].isdigit() else 0
    if len(sys.argv) == 4 and not (1 <= soak <= MAX_SOAK_SECONDS and joins == 1):
        sys.exit("a soak is 1 to 900 seconds of one join")
    lines = [decode_json(line) for line in sys.stdin if line.strip()]
    summary = verdict([line if isinstance(line, dict) else {} for line in lines], joins, *heard(read_listener(sys.argv[2]), joins), soak)
    print(json.dumps(summary))
    sys.exit(0 if summary["pass"] else 1)
