"""Checkpoint waits for recovery and overlapping bots. No network or database."""
import unittest
from pathlib import Path
from typing import cast
import subprocess
from fake_discord import Connection, Discord
from unittest.mock import Mock, patch

from replay import Replay


class Bot:
    def __init__(self):
        self.poll = Mock(return_value=None)
        self.wait = Mock()
        self.send_signal = Mock()
        self.returncode: int | None = None


def connection(session: str, seq: int) -> Connection:
    conn = Connection.__new__(Connection)
    conn.session, conn.seq = session, seq
    return conn


class CheckpointTests(unittest.TestCase):
    def setUp(self):
        self.run_state = Replay.__new__(Replay)
        self.run_state.starting = False
        self.run_state.exits = []
        self.old = connection(session="old", seq=9)
        self.owner = connection(session="new", seq=7)
        self.run_state.owner = self.owner
        self.first = Bot()
        self.run_state.connections = [
            (cast(subprocess.Popen[bytes], self.first), self.old),
            (Mock(poll=Mock(return_value=None)), self.owner),
        ]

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
        stopped = self.first
        stopped.returncode = 1
        stopped.poll.return_value = stopped.returncode
        replacement = connection(session="replacement", seq=2)
        state.bots = []
        state.work = Path(".")
        state.name = "test"
        state.spec = {"bot": "test"}
        state.gateway = Mock(wait=Mock(return_value=replacement))
        state.saved = Mock(return_value=("replacement", "2"))
        with patch("replay.bot_env"), patch("replay.subprocess.Popen"), patch("builtins.open"), patch("replay.time.sleep"):
            self.assertTrue(state.settle())
        self.assertIs(state.owner, replacement)
        self.assertEqual(state.exits, ["bot 1 exited 1"])


class ShutdownTests(unittest.TestCase):
    def deliver(self, kind: str, *bots: Bot):
        state = Replay.__new__(Replay)
        state.bots = [cast(subprocess.Popen[bytes], bot) for bot in bots]
        state.connections = []
        state.exits = []
        state.cases = []
        state.spec = {"delivery": kind}
        state.start_bot = Mock(side_effect=[(bot, None) for bot in bots])
        state.finish = Mock()
        with patch("replay.time.sleep"):
            state.deliver()
        return state.exits

    def test_final_shutdown_reports_both_kinds_of_failure(self):
        running, exited = Bot(), Bot()
        running.poll.return_value = None
        running.wait.return_value = 7
        exited.poll.return_value = exited.wait.return_value = 8
        self.assertEqual(self.deliver("two bots", running, exited),
                         ["bot 1 exited 7", "bot 2 exited 8"])
        exited.send_signal.assert_not_called()

    def test_restart_reports_old_process_once_and_clean_exit_stays_quiet(self):
        old, new = Bot(), Bot()
        old.poll.side_effect = [None, 7]
        old.wait.return_value = 7
        new.poll.return_value = None
        new.wait.return_value = 0
        self.assertEqual(self.deliver("restart", old, new), ["bot 1 exited 7"])
        old.wait.assert_called_once_with(40)
        new.wait.assert_called_once_with(40)


class QuietTests(unittest.TestCase):
    def setUp(self):
        self.state = Replay.__new__(Replay)
        self.state.discord = Mock(spec=Discord, log=[])
        self.psql = Mock()
        self.state.db = Mock(psql=self.psql)
        self.state.name = "test"
        self.now = 0.0

    def advance(self, seconds: float):
        self.now += seconds

    def wait(self, roles=False):
        with patch("replay.time.monotonic", lambda: self.now), patch("replay.time.sleep", self.advance):
            self.state.quiet(roles=roles, members=not roles)

    def test_role_reaction_can_finish_on_next_recovery_sweep(self):
        self.psql.side_effect = lambda *_: "1" if self.now < 55 else "0"
        self.wait(roles=True)
        self.assertGreaterEqual(self.now, 55)

    def test_stuck_role_still_fails_with_queue_details(self):
        self.psql.side_effect = lambda sql, _: "reaction|add|1" if "GROUP BY" in sql else "1"
        with self.assertRaisesRegex(RuntimeError, r"still pending after 60 s .*reaction\|add\|1"):
            self.wait(roles=True)
        self.assertLess(self.now, 61)

    def test_pending_onboarding_stops_replay(self):
        self.psql.return_value = "1"
        with self.assertRaisesRegex(RuntimeError, "still pending"):
            self.wait()
        self.assertGreaterEqual(self.now, 40)
        self.assertLess(self.now, 41)

    def test_onboarding_can_use_the_full_send_lane_wait(self):
        self.psql.side_effect = lambda *_: "1" if self.now < 34 else "0"
        self.wait()
        self.assertGreaterEqual(self.now, 34)

    def test_onboarding_finishes_before_next_event(self):
        self.psql.side_effect = ["1", "0"]
        self.wait()
        self.assertEqual(self.psql.call_count, 2)
        self.assertLess(self.now, 15)


if __name__ == "__main__":
    unittest.main()
