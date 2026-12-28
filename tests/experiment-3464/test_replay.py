"""Checkpoint waits for recovery and overlapping bots. No network or database."""
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

from replay import Replay


class CheckpointTests(unittest.TestCase):
    def setUp(self):
        self.run_state = Replay.__new__(Replay)
        self.run_state.starting = False
        self.run_state.exits = []
        self.old = SimpleNamespace(session="old", seq=9)
        self.owner = SimpleNamespace(session="new", seq=7)
        self.run_state.owner = self.owner
        self.run_state.connections = [(Mock(), self.old), (Mock(), self.owner)]
        for bot, _ in self.run_state.connections:
            bot.poll.return_value = None

    @patch("replay.time.sleep", return_value=None)
    def test_waits_for_owner_not_older_bot(self, _sleep):
        state = self.run_state
        state.saved = Mock(side_effect=[("old", "9"), ("new", "6"), ("new", "7")])
        self.assertTrue(state.settle())
        self.assertEqual(state.saved.call_count, 3)

    @patch("replay.time.monotonic", side_effect=[0, 0, 16])
    @patch("replay.time.sleep", return_value=None)
    def test_uncommitted_membership_times_out(self, _sleep, _clock):
        state = self.run_state
        state.saved = Mock(return_value=("new", "6"))
        self.assertFalse(state.settle())

    def test_replacement_owns_checkpoint_even_in_first_slot(self):
        state = self.run_state
        stopped = state.connections[0][0]
        stopped.returncode = 1
        stopped.poll.return_value = stopped.returncode
        replacement = SimpleNamespace(session="replacement", seq=2)
        state.bots = []
        state.work = Path(".")
        state.name = "test"
        state.spec = {"bot": "test"}
        state.gateway = Mock()
        state.gateway.wait.return_value = replacement
        state.saved = Mock(return_value=("replacement", "2"))
        with patch("replay.bot_env"), patch("replay.subprocess.Popen"), patch("builtins.open"), patch("replay.time.sleep"):
            self.assertTrue(state.settle())
        self.assertIs(state.owner, replacement)
        self.assertEqual(state.exits, ["bot 1 exited 1"])


class QuietTests(unittest.TestCase):
    def setUp(self):
        self.state = Replay.__new__(Replay)
        self.state.discord = SimpleNamespace(log=[])
        self.state.db = Mock()
        self.state.name = "test"
        self.now = 0

    def advance(self, seconds):
        self.now += seconds

    def wait(self):
        with patch("replay.time.monotonic", lambda: self.now), patch("replay.time.sleep", self.advance):
            self.state.quiet(roles=False, members=True)

    def test_pending_onboarding_stops_replay(self):
        self.state.db.psql.return_value = "1"
        with self.assertRaisesRegex(RuntimeError, "still pending"):
            self.wait()
        self.assertGreaterEqual(self.now, 40)
        self.assertLess(self.now, 41)

    def test_onboarding_can_use_the_full_send_lane_wait(self):
        self.state.db.psql.side_effect = lambda *_: "1" if self.now < 34 else "0"
        self.wait()
        self.assertGreaterEqual(self.now, 34)

    def test_onboarding_finishes_before_next_event(self):
        self.state.db.psql.side_effect = ["1", "0"]
        self.wait()
        self.assertEqual(self.state.db.psql.call_count, 2)
        self.assertLess(self.now, 15)


if __name__ == "__main__":
    unittest.main()
