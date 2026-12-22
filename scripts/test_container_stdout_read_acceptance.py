import copy
from datetime import datetime, timedelta, timezone
import fnmatch
import json
from pathlib import Path
import re
import socket
import sys
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import container_stdout_read as reader
from test_container_stdout_read import (
    ACCOUNT,
    END,
    RESPONSE,
    SERVICE,
    FakeTransport,
    run_main,
)

ROOT = Path(__file__).resolve().parent.parent
THIS_FILE = Path(__file__).name

WINDOW_END = datetime(2026, 10, 11, 12, 20, 0, tzinfo=timezone.utc)
WINDOW_START = WINDOW_END - timedelta(minutes=5)
MID = datetime(2026, 10, 11, 12, 18, 0, tzinfo=timezone.utc)

SNOWFLAKE_INT = 987654321098765432
SNOWFLAKE_TEXT = str(SNOWFLAKE_INT)
CANONICAL_RUN_ID = "1791721100000000000-1"
# Assembled at run time so no scanner mistakes the sentinel for a real id.
SENTINEL = "sentinel-" + "7" * 18
BAD_RESPONSE_LINE = "container_stdout_read: read failed (bad_response)"

_MISSING = object()

def ms(moment):
    return int(moment.timestamp() * 1000)

def make_event(moment=MID, message="probe line", raw_timestamp=_MISSING, **source):
    event = {
        "dataset": "containers",
        "source": {"message": message, **source},
        "$metadata": {"service": SERVICE, "level": "info", "message": message},
    }
    event["timestamp"] = ms(moment) if raw_timestamp is _MISSING else raw_timestamp
    return event

def answer_with(events):
    answer = copy.deepcopy(RESPONSE)
    answer["result"]["events"]["events"] = events
    return answer

class AcceptanceBase(unittest.TestCase):
    def setUp(self):
        refused = AssertionError("network access is disabled in this suite")
        for patcher in (mock.patch.object(socket.socket, "connect", side_effect=refused),
                        mock.patch.object(socket, "create_connection", side_effect=refused)):
            patcher.start()
            self.addCleanup(patcher.stop)

    def cli(self, events, limit=None, minutes=5):
        transport = FakeTransport(answer_with(events))
        argv = ["--service", SERVICE, "--end", END, "--minutes", str(minutes),
                "--account-id", ACCOUNT]
        if limit is not None:
            argv += ["--limit", str(limit)]
        code, out, err = run_main(argv, transport)
        return code, out, err, transport

    def packet(self, events, **kwargs):
        code, out, err, _ = self.cli(events, **kwargs)
        self.assertEqual((code, err), (0, ""), out)
        return json.loads(out), out

    def assert_failed_closed(self, events, hidden=(), **kwargs):
        code, out, err, transport = self.cli(events, **kwargs)
        self.assertEqual(code, 1)
        self.assertEqual(out, "", "a failed read must print no partial JSON")
        self.assertEqual(err.strip(), BAD_RESPONSE_LINE)
        for marker in hidden:
            self.assertNotIn(marker, out)
            self.assertNotIn(marker, err)
        return transport

class ScalarRedactionAcceptance(AcceptanceBase):

    def test_integer_snowflake_in_any_kept_field_becomes_the_id_marker(self):
        for key in ("code", "count", "revision", "step", "error_class"):
            with self.subTest(key=key):
                packet, out = self.packet([make_event(**{key: SNOWFLAKE_INT})])
                self.assertEqual(packet["events"][0][key], "[id]")
                self.assertEqual(packet["redactions"], 1)
                self.assertNotIn(SNOWFLAKE_TEXT, out)

class WindowAcceptance(AcceptanceBase):

    def test_one_out_of_window_event_fails_the_whole_packet(self):
        marker = "partialpacketmarker"
        events = [
            make_event(MID, marker),
            make_event(WINDOW_START - timedelta(seconds=1), "stale"),
        ]
        self.assert_failed_closed(events, hidden=(marker, "stale"))

class LimitAcceptance(AcceptanceBase):
    def valid_events(self, count):
        base = WINDOW_START + timedelta(seconds=30)
        newest_first = [make_event(base + timedelta(seconds=10 * i), f"line {i}")
                        for i in range(count)]
        return list(reversed(newest_first))

    def test_more_events_than_the_requested_limit_fails_closed(self):
        for limit, count in ((1, 2), (2, 3), (4, 5)):
            with self.subTest(limit=limit, count=count):
                events = self.valid_events(count)
                events[0]["source"]["message"] = "over " + SENTINEL
                events[0]["$metadata"]["message"] = "over " + SENTINEL
                transport = self.assert_failed_closed(events, hidden=(SENTINEL,), limit=limit)
                self.assertEqual(len(transport.calls), 1)
                self.assertEqual(transport.calls[0][2]["limit"], limit)


if __name__ == "__main__":
    unittest.main()
