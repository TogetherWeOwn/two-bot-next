"""Sends one typing second again after a quiet time, to the real bot, and reads the stored total after each copy.

  python3 quiet.py --bot target/debug/two-bot --label after --work /tmp/x3464-quiet --out quiet.json

Each copy has a new sequence. It takes the options of replay.py and 16 minutes, because the wait is real.
"""

import sys
import time

import replay

# case -> (seconds with nothing sent, the replay case sent right before the copies)
CASES = {
    "285 s quiet": (285, None),
    "310 s quiet": (310, None),
    "900 s quiet": (900, None),
    "310 s quiet, then a message": (310, "message sent"),
    "310 s quiet, then other typing": (310, "typing, older second last"),
}


class Quiet(replay.Replay):
    def store(self, event):
        """Send one event, wait until the bot saved it, and read the member's typing total."""
        self.connections[0][1].dispatch(*event)
        if not self.settle([self.connections[0][1]], 30):
            raise RuntimeError(f"{event[0]} was not saved")
        return int(self.db.psql("SELECT coalesce(sum(dispatch_count), 0) FROM event_store WHERE event_type = "
                                f"'TYPING_START_ROLLUP' AND user_id = '{self.typing[1]['user_id']}'", self.name))

    def deliver(self):
        wait, between = CASES[self.spec["delivery"]]
        events = {case.name: case.event for case in self.cases}
        self.typing = events["typing"]
        self.connections.append(self.start_bot())
        self.totals = {"first": self.store(self.typing)}
        time.sleep(wait)
        if between:
            self.store(events[between])
        self.totals["copy"] = self.store(self.typing)
        self.totals["retry"] = self.store(self.typing)
        self.stop_bot(self.connections[0][0])

    def effects(self):
        return self.totals


replay.Replay, replay.DELIVERIES, replay.__file__ = Quiet, CASES, __file__
if __name__ == "__main__":
    if sys.argv[1:2] == ["--inside"]:
        replay.inside(sys.argv[2])
    sys.exit(replay.main())
