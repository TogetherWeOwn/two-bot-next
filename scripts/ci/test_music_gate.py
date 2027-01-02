import json
import subprocess
import sys
import tempfile
from typing import cast
import unittest
from pathlib import Path

GATE = Path(__file__).with_name("music_gate.py")
DELIVERED = {"self_deaf": True, "opus_frames_sent": 55, "close_4017": 0, "media_datagrams": 0, "start_to_audio_ms": 100}
FAILED = {**DELIVERED, "opus_frames_sent": 0, "start_to_audio_ms": None}
UNMEASURED = {**FAILED, "close_4017": None, "media_datagrams": None}


def lines(bodies, statuses=None):
    return [{"join": n, "status": (statuses or {}).get(n, "200" if body is DELIVERED else "503"), "at": "t",
             "body": json.dumps({"receipt": body if isinstance(body, str) else json.dumps({"ssrc": n, **body}), "stop_confirmed": True})}
            for n, body in enumerate(bodies, 1)]


def listener_result(ssrcs, **fields):
    value = {"ok": True, "close_4017": 0, "joins_heard": len(ssrcs), "heard_ssrcs": ssrcs, **fields}
    return json.dumps({"listener": value}) + "\n"


def summary_for(rows, joins=50, listener=None, soak=None):
    text = "".join(json.dumps(row) + "\n" for row in rows)
    if listener is None:
        listener = listener_result(list(range(1, joins + 1)))
    with tempfile.TemporaryDirectory() as scratch:
        path = Path(scratch, "listener")
        path.write_text(listener)
        result = subprocess.run([sys.executable, str(GATE), str(joins), str(path), *([str(soak)] if soak else [])],
                                input=text, capture_output=True, text=True, timeout=30)
    summary = json.loads(result.stdout)
    if (result.returncode == 0) != summary["pass"]:
        raise AssertionError(result)
    return summary


def gate(rows, joins=50, listener=None):
    return summary_for(rows, joins, listener)["pass"]


def hist(*n, max_us):
    return {"le_ms": [21, 25, 30, 40, 60, 100, 250], "n": [*n, *[0] * (8 - len(n))], "max_us": max_us}


CLEAN = {"counters": {"frames_sent": 30000, "frames_expected": 30000, "underruns": 0}, "gap": hist(29000, 990, 9, max_us=30500)}
DROPOUT = {"counters": {"frames_sent": 29994, "frames_expected": 30000, "underruns": 1},
           "gap": hist(29000, 990, 3, 0, 1, max_us=120000)}
HEARD = {"media_datagrams": 29990, "arrival": hist(28000, 1990, 9, 0, 0, 0, 1, max_us=180000)}


def soaked(cadence=CLEAN, heard=HEARD, seconds=600):
    rows = lines([{**DELIVERED, "cadence": cadence}], {1: "200"})
    return summary_for(rows, joins=1, listener=listener_result([1], **heard), soak=seconds)


class MusicGateTests(unittest.TestCase):
    def test_saturation_requires_refusal_confirmed_exit_and_reused_slot_with_playback(self):
        sessions = [{"identity": identity, "epoch": epoch, "receipt": json.dumps({**DELIVERED, "ssrc": 12})}
                    for identity, epoch in ((1, 5), (2, 8), (3, 2), (1, 6))]
        answer = {"fourth_refused": True, "exit_confirmed": True, "sessions": sessions}
        for status, value, passed in [
            ("200", answer, True), ("502", answer, False),
            ("200", {**answer, "fourth_refused": False}, False),
            ("200", {**answer, "exit_confirmed": False}, False),
            ("200", {**answer, "sessions": sessions[:3] + [{**sessions[3], "epoch": 5}]}, False),
            ("200", {**answer, "sessions": sessions[:3] + [{**sessions[3], "receipt": "{}"}]}, False),
        ]:
            result = subprocess.run([sys.executable, str(GATE), "saturation", status], input=json.dumps(value),
                                    capture_output=True, text=True, timeout=5)
            self.assertEqual(result.returncode, 0 if passed else 1)
            self.assertIs(json.loads(result.stdout)["pass"], passed)

    def test_scoped_saturation_requires_two_nonzero_room_and_player_matches(self):
        rooms = [f"20000000000000000{i}" for i in range(1, 5)]
        sessions: list[dict[str, object]] = [{"identity": identity, "epoch": epoch, "room": room}
                                              for identity, epoch, room in zip((1, 2, 3, 1), (5, 8, 2, 6), rooms)]
        for i, session in enumerate(sessions[:2], 1):
            session["receipt"] = json.dumps({**DELIVERED, "ssrc": i})
        answer: dict[str, object] = {"fourth_refused": True, "exit_confirmed": True, "sessions": sessions}
        reserved = listener_result([1], media_datagrams=55)
        main = listener_result([2], media_datagrams=50)
        with tempfile.TemporaryDirectory() as scratch:
            first, second = Path(scratch, "reserved"), Path(scratch, "main")
            first.write_text(reserved)
            for room, observation, matches in [
                (rooms[1], main, 2),
                (rooms[2], main, 1),
                (rooms[1], reserved, 1),
                (rooms[1], listener_result([2], media_datagrams=0), 1),
                (rooms[1], listener_result([2], media_datagrams=50, close_4017=1), 1),
            ]:
                with self.subTest(room=room, listener=observation):
                    second.write_text(observation)
                    result = subprocess.run([sys.executable, str(GATE), "saturation", "200", rooms[0],
                                             str(first), room, str(second)], input=json.dumps(answer),
                                            capture_output=True, text=True, timeout=5)
                    report = cast(dict[str, object], json.loads(result.stdout))
                    self.assertEqual(report["listeners_matched"], matches)
                    self.assertEqual(report["receive_scope"], 2)
                    self.assertEqual(result.returncode, 0 if matches == 2 else 1)

    def test_start_to_audio_distinguishes_success_failure_and_unmeasured(self):
        successes = [{**DELIVERED, "start_to_audio_ms": value} for value in reversed(range(49))]
        verdict = summary_for(lines([*successes, FAILED], dict.fromkeys(range(1, 50), "200")),
                              listener=listener_result(list(range(1, 50))))
        self.assertTrue(verdict["pass"])
        self.assertEqual(verdict["start_to_audio"], {"samples": 49, "failures": 1, "p50_ms": 24, "p95_ms": 46})

        no_audio = summary_for(lines([FAILED]), joins=1, listener=listener_result([]))
        self.assertEqual(no_audio["start_to_audio"], {"samples": 0, "failures": 1, "p50_ms": None, "p95_ms": None})

        largest = summary_for(lines([{**DELIVERED, "start_to_audio_ms": (1 << 64) - 1}], {1: "200"}), joins=1)
        self.assertTrue(largest["pass"])
        self.assertEqual(largest["start_to_audio"]["p95_ms"], (1 << 64) - 1)

        missing = {key: value for key, value in DELIVERED.items() if key != "start_to_audio_ms"}
        invalid = [missing, {**FAILED, "start_to_audio_ms": 50}]
        invalid.extend({**DELIVERED, "start_to_audio_ms": value} for value in (None, -1, True, "30", 1.5, 1 << 64))
        for body in invalid:
            with self.subTest(body=body):
                verdict = summary_for(lines([body], {1: "200"}), joins=1)
                self.assertFalse(verdict["pass"])
                self.assertEqual(verdict["unmeasured"], 1)
                self.assertEqual(verdict["start_to_audio"]["failures"], 0)

    def test_an_unmeasured_join_still_names_its_failure(self):
        body = {**UNMEASURED, "failure": "Timeout", "cadence": {"slot": "1", "counters": {"frames_sent": 14000}}}
        verdict = summary_for(lines([body]), joins=1, listener=listener_result([]))
        self.assertEqual(verdict["receipts"][0], {
            "join": 1, "status": "503", "measured": False, "failure": "Timeout", "cadence": {"counters": {"frames_sent": 14000}}})
        hostile = {**UNMEASURED, "failure": "Timeout\nsecret=1"}
        self.assertNotIn("failure", summary_for(lines([hostile]), joins=1, listener=listener_result([]))["receipts"][0])

    def test_cadence_reaches_the_summary_as_numbers_only(self):
        cadence = {"slot": "1", "counters": {"frames_sent": 55}, "gap": {"le_ms": [21], "n": [3, 0], "max_us": 20500}}
        verdict = summary_for(lines([{**DELIVERED, "cadence": cadence}], {1: "200"}), joins=1)
        self.assertEqual(verdict["receipts"][0]["cadence"], {k: v for k, v in cadence.items() if k != "slot"})

    def test_a_soak_passes_only_a_clean_send_cadence_and_prints_its_numbers(self):
        clean = soaked()
        self.assertTrue(clean["pass"])
        self.assertEqual(clean["soak"]["sender"], {"gaps": 29999, "over_40": 0, "over_100": 0, "over_250": 0, "max_ms": 30.5,
                                                   "p99_ms": 25, "frames_sent": 30000, "frames_expected": 30000,
                                                   "underruns": 0, "frames_wanted": 30000, "ok": True})
        self.assertEqual(clean["listener"]["arrival"]["over_100"], 1)
        self.assertTrue(summary_for(lines([{**DELIVERED, "cadence": DROPOUT}], {1: "200"}), joins=1)["pass"])
        for name, cadence in {
            "stall": DROPOUT,
            "gap above 40 ms": {**CLEAN, "gap": hist(29000, 990, 8, 0, 1, max_us=61000)},
            "p99 above 25 ms": {**CLEAN, "gap": hist(20000, 5000, 4999, max_us=30000)},
            "underrun": {**CLEAN, "counters": {**CLEAN["counters"], "underruns": 1}},
            "frames short of the soak": {**CLEAN, "counters": {**CLEAN["counters"], "frames_sent": 29699, "frames_expected": 29699}},
            "frames short of expected": {**CLEAN, "counters": {**CLEAN["counters"], "frames_expected": 30400}},
            "no cadence": {}, "other bounds": {**CLEAN, "gap": {**CLEAN["gap"], "le_ms": [20]}},
        }.items():
            with self.subTest(name):
                self.assertFalse(soaked(cadence)["pass"])
        self.assertTrue(soaked(CLEAN, seconds=599)["pass"])
        self.assertFalse(soaked(DROPOUT, seconds=600)["soak"]["sender"]["ok"])

    def test_a_soak_listener_tolerates_jitter_but_not_an_outage_or_loss(self):
        for name, heard, passed in [
            ("jitter", {**HEARD, "arrival": hist(20000, 7000, 1500, 400, 80, 19, max_us=240000)}, True),
            ("a gap above 250 ms", {**HEARD, "arrival": hist(28000, 1990, 9, 0, 0, 0, 0, 1, max_us=300000)}, False),
            ("0.5% of gaps above 100 ms", {**HEARD, "arrival": hist(28000, 1000, 0, 0, 0, 0, 150, max_us=200000)}, False),
            ("loss", {**HEARD, "media_datagrams": 29300}, False),
            ("no arrivals", {**HEARD, "arrival": hist(max_us=0)}, False),
            ("no arrival report", {"media_datagrams": 29990}, False),
        ]:
            with self.subTest(name):
                self.assertIs(soaked(heard=heard)["pass"], passed)

    def test_one_measured_miss_passes_but_two_misses_4017_or_media_fail(self):
        self.assertTrue(gate(lines([DELIVERED] * 50)))
        self.assertTrue(gate(lines([DELIVERED] * 49 + [FAILED])))
        self.assertFalse(gate(lines([DELIVERED] * 48 + [FAILED] * 2)))
        self.assertFalse(gate(lines([DELIVERED] * 49 + [{**FAILED, "close_4017": 1}])))
        self.assertFalse(gate(lines([DELIVERED] * 49 + [{**DELIVERED, "media_datagrams": 1}])))

    def test_missing_malformed_or_partial_evidence_fails(self):
        for body in [UNMEASURED, {**FAILED, "media_datagrams": -1}, {**FAILED, "media_datagrams": 0.5},
                     {**FAILED, "close_4017": "0"}, {**FAILED, "close_4017": False},
                     {"close_4017": 0, "media_datagrams": 0},
                     {**FAILED, "self_deaf": "true"}, {**FAILED, "opus_frames_sent": True}, "", "not json", "[]",
                     '{"self_deaf":true,"opus_frames_sent":0,"close_4017":1,"close_4017":0,"media_datagrams":0}']:
            with self.subTest(body=body):
                self.assertFalse(gate(lines([DELIVERED] * 49 + [body])))
        failed_transfer = lines([DELIVERED] * 49 + [""], {50: "000"})
        failed_transfer[49]["body"] = ""
        self.assertFalse(gate(failed_transfer))
        unconfirmed, outer_twin = lines([DELIVERED] * 50), lines([DELIVERED] * 50)
        unconfirmed[49]["body"] = json.dumps({"receipt": json.dumps(DELIVERED), "stop_confirmed": False})
        outer_twin[49]["body"] = '{"receipt":%s,"stop_confirmed":false,"stop_confirmed":true}' % json.dumps(json.dumps(FAILED))
        status_000, no_status, numeric, oversized = (lines([DELIVERED] * 49 + [FAILED]) for _ in range(4))
        status_000[49]["status"] = "000"
        del no_status[49]["status"]
        numeric[49]["status"] = 503
        oversized[49]["body"] = oversized[49]["body"][:-1] + ', "pad": "%s"}' % ("x" * 4096)
        nested = lines([DELIVERED] * 49 + ["[" * 200 + "]" * 200])
        bom = lines([DELIVERED] * 49 + ["\ufeff" + json.dumps(FAILED)])
        for rows in (unconfirmed, outer_twin, status_000, no_status, numeric, oversized, nested, bom):
            self.assertFalse(gate(rows))

    def test_exactly_one_receipt_per_join(self):
        self.assertFalse(gate(lines([DELIVERED] * 49)))
        self.assertFalse(gate(lines([DELIVERED] * 50 + [FAILED])))
        duplicate = lines([DELIVERED] * 50)
        duplicate[49]["join"] = 49
        self.assertFalse(gate(duplicate))
        for bad in ("50", True, None):
            rows = lines([DELIVERED] * 50)
            rows[49]["join"] = bad
            with self.subTest(join=bad):
                self.assertFalse(gate(rows))
        self.assertTrue(gate(lines([DELIVERED]), joins=1))

    def test_the_join_count_is_bounded(self):
        for joins in ("0", "51", "x"):
            with self.subTest(joins=joins):
                result = subprocess.run([sys.executable, str(GATE), joins, "listener"], input="", capture_output=True,
                                        text=True, timeout=30)
                self.assertEqual(result.returncode, 1)
                self.assertIn("joins must be 1 to 50", result.stderr)

    def test_the_listener_must_stay_and_hear_the_player_on_each_join(self):
        def result(**fields):
            return listener_result(list(range(1, 51)), **fields)
        self.assertTrue(gate(lines([DELIVERED] * 50), listener=listener_result(list(range(1, 50)))))
        for listener in ["", result(joins_heard=1), result(joins_heard=48), result(joins_heard=None),
                         result(ok=False, failure="Gateway"), result(close_4017=1), result(close_4017=False),
                         result(close_4017=0.0), result(joins_heard=50.0), json.dumps({"listener": [1]}) + "\n",
                         result(failure="x" * 1024), result() + result()]:
            with self.subTest(listener=listener[-80:]):
                self.assertFalse(gate(lines([DELIVERED] * 50), listener=listener))

    def test_delivery_and_listener_credit_must_match_the_same_joins(self):
        attempts = lines([DELIVERED] * 49 + [FAILED])
        self.assertFalse(gate(attempts, listener=listener_result(list(range(2, 51)))))
        self.assertTrue(gate(attempts, listener=listener_result(list(range(1, 50)))))
        self.assertFalse(gate(lines([DELIVERED]), joins=1, listener=listener_result([1, 2])))
        for invalid in ([*range(1, 50), 49], [*range(1, 50), 51], list(range(1, 52))):
            with self.subTest(observations=invalid):
                self.assertFalse(gate(attempts, listener=listener_result(invalid)))
        ambiguous = lines([DELIVERED] * 49 + [{**FAILED, "ssrc": 49}])
        self.assertFalse(gate(ambiguous, listener=listener_result(list(range(1, 50)))))


if __name__ == "__main__":
    unittest.main()
