#!/usr/bin/env python3
"""Phase 4c join gate (deploy-music-staging.yml): one JSON line per join on stdin, each
{join, status, at, body} with the Worker's answer raw, and the DAVE listener's result file.
Passes (exit 0) only with exactly one receipt per join 1..N, every receipt measured, >=98%
sent and heard on the same joins, zero 4017 and player ingress, and a listener that
stayed without a 4017. With soak seconds as a third argument it also gates the sender's send cadence
and the listener's arrival gaps (docs/music-voice-node-spike.md)."""
import json
import sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json

COUNTERS = ("opus_frames_sent", "close_4017", "media_datagrams")
STATUSES = {"000", "200", "401", "404", "409", "502", "503"}
LISTENER_LIMIT = 1024
MAX_LATENCY_MS = (1 << 64) - 1
MAX_SOAK_SECONDS = 900
# music-worker cadence.rs GAP_MS: both sides count gaps in these buckets, the last being "above 250".
GAP_MS = [21, 25, 30, 40, 60, 100, 250]


def count(value) -> bool:
    return type(value) is int and value >= 0


def numbers(value):
    """The numbers in a container's cadence summary, and the lists and objects of them; nothing else."""
    if type(value) in (int, float) or isinstance(value, list) and all(type(n) in (int, float) for n in value):
        return value
    if isinstance(value, dict):
        return {k: n for k, v in value.items() if (n := numbers(v)) is not None}
    return None


def gaps(hist) -> dict | None:
    """A gap histogram in the GAP_MS buckets as numbers; a gap counts as over a bound when its bucket lies above it."""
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
    """The send cadence over a soak: no gap above 40 ms, p99 gap bucket at most 25 ms, no underrun, and at least
    99% of the soak's frames sent (and of those the container itself expected)."""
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
    """A GitHub runner's network is noisy, so only a real outage fails: no gap above 250 ms, under 0.5% above
    100 ms, and at least 98% of the sent frames heard."""
    arrival, heard = listener.get("arrival"), listener.get("media_datagrams")
    return (arrival is not None and arrival["gaps"] > 0 and arrival["over_250"] == 0
            and arrival["over_100"] * 200 < arrival["gaps"] and heard is not None and heard * 100 >= sent * 98)


def valid_ssrc(value) -> bool:
    return type(value) is int and 0 < value <= 0xFFFFFFFF


def strict(text) -> dict | None:
    """One JSON object, duplicate keys and non-finite numbers refused."""
    try:
        value = decode_json(text) if isinstance(text, str) else None
    except (ValueError, RecursionError):  # past the nesting limit is unmeasured, not a crash
        return None
    return value if isinstance(value, dict) else None


def unmeasured(line: dict) -> dict:
    """What an unmeasured join still says: the player's failure name (a bare identifier) and its
    cadence numbers, from a receipt the gate refused only for another field."""
    raw = line.get("body")
    answer = strict(raw) if isinstance(raw, str) and len(raw.encode()) <= 4096 else None
    body = strict(answer.get("receipt")) if answer else None
    failure = body.get("failure") if body else None
    return {"measured": False,
            **({"failure": failure} if isinstance(failure, str) and failure.isalpha() and failure.isascii() and len(failure) <= 24 else {}),
            **({"cadence": numbers(body.get("cadence"))} if body and isinstance(body.get("cadence"), dict) else {})}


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


def heard(text: str, joins: int) -> tuple[dict, set[int] | None]:
    """One bounded result. Its SSRCs stay private to the join matcher."""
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
    # Typed evidence per join; the raw bodies stay out of the log and summary.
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
        # One join: the soak's own receipt is the sender's evidence.
        cadence = measured[0][1].get("cadence") if len(measured) == 1 else None
        sender = sender_soak(cadence, soak)
        sent = sender.get("frames_sent", 0)
        out["soak"] = {"seconds": soak, "sender": sender, "listener_ok": listener_soak(listener, sent)}
        out["pass"] = out["pass"] and sender["ok"] and out["soak"]["listener_ok"]
    return out


def saturation(status: str, raw: str) -> dict:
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
    played = sum(r is not None and r["self_deaf"] and r["opus_frames_sent"] > 0
                 and r["close_4017"] == 0 and r["media_datagrams"] == 0 for r in receipts)
    refused = answer.get("fourth_refused") is True
    exited = answer.get("exit_confirmed") is True
    return {"fourth_refused": refused, "exit_confirmed": exited, "slot_reassigned": reused,
            "sessions_played": played, "pass": status == "200" and refused and exited and reused and played == 4}


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "saturation":
        data = sys.stdin.buffer.read(8193)
        try:
            raw = data.decode("utf-8") if len(data) <= 8192 else ""
        except UnicodeDecodeError:
            raw = ""
        report = saturation(sys.argv[2], raw)
        print(json.dumps(report))
        sys.exit(0 if report["pass"] else 1)
    joins = int(sys.argv[1]) if len(sys.argv) in (3, 4) and sys.argv[1].isdigit() else 0
    if not 1 <= joins <= 50:
        sys.exit("joins must be 1 to 50")
    soak = int(sys.argv[3]) if len(sys.argv) == 4 and sys.argv[3].isdigit() else 0
    if len(sys.argv) == 4 and not (1 <= soak <= MAX_SOAK_SECONDS and joins == 1):
        sys.exit("a soak is 1 to 900 seconds of one join")
    lines = [decode_json(line) for line in sys.stdin if line.strip()]
    try:
        with Path(sys.argv[2]).open("rb") as file:
            data = file.read(LISTENER_LIMIT + 1)
        listener = data.decode("utf-8") if len(data) <= LISTENER_LIMIT else ""
    except (OSError, UnicodeDecodeError):
        listener = ""
    summary = verdict([line if isinstance(line, dict) else {} for line in lines], joins, *heard(listener, joins), soak)
    print(json.dumps(summary))
    sys.exit(0 if summary["pass"] else 1)
