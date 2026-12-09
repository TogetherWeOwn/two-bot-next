"""Gate 5 outage measurement regressions: synthetic fixtures only, no staging."""

import contextlib
import io
import os
import tempfile
import unittest
from datetime import timedelta

from gate5_outage import main, parse_ts, summarize

# Fixtures below run past END; coverage of the interval is tested separately.
START = "2026-10-01T00:00:00Z"
END = "2026-10-01T00:00:01Z"
INTERVAL = ("--interval-start", START, "--interval-end", END)

def run(text, start=START, end=END):
    return summarize(io.StringIO(text), parse_ts(start), parse_ts(end))

def cadence_log(first, seconds, step):
    base = parse_ts(first)
    return "".join(
        '{"ts": "%s", "event": "readyz_ok"}\n' % (base + timedelta(seconds=offset)).isoformat()
        for offset in range(0, seconds + 1, step))

def cli(content, *args):
    with tempfile.TemporaryDirectory() as tmp:
        path = os.path.join(tmp, "tick-log.jsonl")
        with open(path, "wb") as handle:
            handle.write(content)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            code = main([path, *args])
    return code, out.getvalue()

class Gate5OutageTests(unittest.TestCase):

    def test_short_capture_of_longer_interval_is_not_verified(self):
        summary = run(cadence_log(START, 600, 30), end="2026-10-01T04:00:00Z")
        self.assertEqual(summary["verdict"], "NOT VERIFIED")

if __name__ == "__main__":
    unittest.main()
