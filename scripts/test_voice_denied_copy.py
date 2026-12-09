#!/usr/bin/env python3
"""Offline voice-room denied-copy fixtures; stdlib only, no network access."""

import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import voice_denied_copy as denied  # noqa: E402

REPO = Path(__file__).resolve().parent.parent
VOICE_ROOMS = REPO / "crates" / "bot" / "src" / "voice_rooms.rs"
ROOM_HTTP = REPO / "crates" / "discord" / "src" / "voice_rooms.rs"
REPLIES = REPO / "crates" / "core" / "src" / "router" / "replies.rs"

EXPECTED_NAMES = {
    "create_member_denied", "create_bot_denied",
    "create_required_role", "create_command_restricted",
    "join_not_occupant", "join_not_a_room", "join_not_in_room",
    "move_bot_denied", "generic_failure_contrast",
}

class DeniedCopyTests(unittest.TestCase):
    def setUp(self):
        # Any real HTTP is a test failure: the classifier never fetches.
        guard = mock.patch("urllib.request.OpenerDirector.open",
                           side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        self.pack = denied.load_pack()

    def test_create_member_denial_matches_the_handler_source(self):
        self.assertIn(denied.CREATE_MEMBER_DENIAL, VOICE_ROOMS.read_text())

# A unique marker, readable on purpose so a leak is unmistakable and no
# credential-shaped literal is stored anywhere in this file.
HOSTILE_SENTINEL = "VoiceDeniedNeverEcho4Z"

TRUTHY_NON_STRINGS = (123, -1, 4.5, True, b"reply-bytes", ["not", "a", "string"],
                      {"text": "x"}, ("x",), {"x"})


class HostilePackTests(unittest.TestCase):
    """Malformed packs are fixed refusals that never echo hostile bytes."""

    def assert_fixed_cases_refusal(self, pack, label):
        with self.assertRaises(ValueError, msg=f"no fixed cases refusal in {label}") as caught:
            denied.classify_pack(pack)
        self.assertIn("cases", str(caught.exception),
                      f"pack refusal does not name cases in {label}")
        self.assertNotIn(HOSTILE_SENTINEL, str(caught.exception),
                         f"pack refusal echoes hostile bytes in {label}")

    def assert_fixed_case_refusal(self, pack, label):
        with self.assertRaises(ValueError, msg=f"no fixed case refusal in {label}") as caught:
            denied.classify_pack(pack)
        self.assertIn("case", str(caught.exception).lower(),
                      f"case refusal does not name the case in {label}")
        self.assertNotIn(HOSTILE_SENTINEL, str(caught.exception),
                         f"case refusal echoes hostile bytes in {label}")

if __name__ == "__main__":
    unittest.main()
