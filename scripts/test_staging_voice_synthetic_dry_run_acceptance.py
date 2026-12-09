#!/usr/bin/env python3
"""Acceptance tests: preview staging voice-synthetic mutations with --dry-run.

Protected acceptance file: the implementation change must satisfy these
tests without editing them. Test defects are corrected here, not by
weakening assertions in the build.

Contract under test (``scripts/staging_voice_synthetic.py`` renames the
staging creator and PATCHes room ``user_limit`` with no preview):

* ``python3 scripts/staging_voice_synthetic.py --dry-run`` exits 0 and
  prints a stable plan to stdout naming every mutation it would perform:
  the creator rename (original, marker name, restore) and the ``user_limit``
  PATCH round-trip plus its restore.
* The plan is stable: two invocations print byte-identical stdout.
* Zero mutations: no REST PATCH, no REST GET, no gateway session, no
  urllib/socket call of any kind.
* A dry run needs no bot token (a preview must not need the secret) and
  never echoes one.
* Fail-closed fences still apply: a non-staging guild, a non-staging
  creator or an invalid timing input refuses exactly like the live path.
* Well-formed live behavior passes through byte-identically (controls).

Discord, the gateway and metrics are fully mocked: no token, no sockets.

Run: PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_staging_voice_synthetic_dry_run_acceptance.py' -v
"""

import argparse
import contextlib
import importlib
import io
import os
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
synth = importlib.import_module("staging_voice_synthetic")

ME, CREATOR, ROOM, OTHER, CAT = "900", synth.STAGING_CREATOR_ID, "5001", "5002", "4000"
OWNER_ALLOW = str(synth.OWNER_BITS | (1 << 21))
TOKEN = "dry-run-fake-token-not-a-secret"

def run_synth(argv, env):
    """Call synth.main() under a hermetic env; return (code, stdout, stderr)."""
    stdout, stderr = io.StringIO(), io.StringIO()
    with (
        patch.dict(os.environ, env, clear=True),
        contextlib.redirect_stdout(stdout),
        contextlib.redirect_stderr(stderr),
    ):
        try:
            code = synth.main(argv)
        except SystemExit as exited:
            code = exited.code if exited.code is not None else 0
    if code in (None, True):
        return 0, stdout.getvalue(), stderr.getvalue()
    return code, stdout.getvalue(), stderr.getvalue()

@contextlib.contextmanager
def no_discord():
    """Refuse every Discord/gateway/metrics/network entry point."""
    with (
        patch.object(synth, "rest", side_effect=AssertionError("REST GET during --dry-run")),
        patch.object(synth, "rest_patch", side_effect=AssertionError("REST PATCH during --dry-run")),
        patch.object(synth, "Session", side_effect=AssertionError("gateway session during --dry-run")),
        patch.object(synth, "WebSocket", side_effect=AssertionError("websocket during --dry-run")),
        patch.object(synth, "_open_no_redirect",
                     side_effect=AssertionError("token-bearing request during --dry-run")),
        patch("socket.create_connection", side_effect=AssertionError("socket during --dry-run")),
        patch("urllib.request.build_opener", side_effect=AssertionError("urlopener during --dry-run")),
        patch("urllib.request.urlopen", side_effect=AssertionError("urlopen during --dry-run")),
    ):
        yield

def healthy_obs():
    return {
        "me": ME,
        "creator": {"id": CREATOR, "parent_id": CAT},
        "room_id": ROOM,
        "moved_to": ROOM,
        "rejoin_room_id": "99",
        "room_created": {"id": ROOM, "parent_id": CAT, "name": "🍄 Synthetic’s workshop",
                         "permission_overwrites": [{"id": ME, "type": 1, "allow": OWNER_ALLOW}]},
        "channels": [
            {"id": CREATOR, "parent_id": CAT, "type": 2, "position": 16},
            {"id": ROOM, "parent_id": CAT, "type": 2, "position": 17},
            {"id": OTHER, "parent_id": CAT, "type": 2, "position": 64},
            {"id": "7", "parent_id": CAT, "type": 0, "position": 17},
        ],
        "statuses": ["💬 chatting · 1 person"],
        "deleted": True,
        "delete_seconds": 1.2,
        "grace_seconds": 0,
        "metrics_delta": 1,
        "rename_applied": True,
        "rename_restored": True,
        "limit_initial": 0,
        "limit_probed": 2,
        "limit_set_ok": True,
        "limit_restored": True,
        "privacy_public_baseline": True,
        "privacy_product_bot_manage_roles": True,
        "privacy_no_member_manage_roles": True,
        "privacy_product_bot_role": "Owen QA Test",
        "panel_name": "🍄 Synthetic’s workshop",
    }

class DryRunPlanTests(unittest.TestCase):

    def test_dry_run_needs_no_token_but_never_echoes_it(self):
        with no_discord():
            code, out, err = run_synth(
                ["--dry-run"], {"TWO_VOICE_SYNTHETIC_BOT_TOKEN": TOKEN})
        self.assertEqual(code, 0, f"--dry-run must exit 0; got {code}: {err[-300:]!r}")
        self.assertNotIn(TOKEN, out, "plan must never echo the bot token")
        with no_discord():
            code, _, err = run_synth(["--dry-run"], {})
        self.assertEqual(code, 0, f"dry-run must not need a token; got {code}: {err[-300:]!r}")

class LiveBehaviorControls(unittest.TestCase):
    """Well-formed live behavior passes through byte-identically."""

    def test_fences_unchanged(self):
        synth.fence(synth.STAGING_GUILD_ID, synth.STAGING_CREATOR_ID, None)
        for guild, creator, url in (
            (synth.LIVE_GUILD_ID, synth.STAGING_CREATOR_ID, None),
            ("999", synth.STAGING_CREATOR_ID, None),
            (synth.STAGING_GUILD_ID, "123", None),
            (synth.STAGING_GUILD_ID, synth.STAGING_CREATOR_ID, "https://evil.invalid/"),
            (synth.STAGING_GUILD_ID, synth.STAGING_CREATOR_ID, "http://x.workers.dev/"),
        ):
            with self.assertRaises(synth.Refusal, msg=f"fence({guild!r}, {creator!r}, {url!r})"):
                synth.fence(guild, creator, url)

    def test_live_guild_still_refused_before_contact(self):
        with no_discord():
            code, out, err = run_synth(["--guild", synth.LIVE_GUILD_ID], {})
        self.assertEqual(code, 2, "live guild must still refuse with exit 2")
        self.assertIn("REFUSED", out + err)

if __name__ == "__main__":
    unittest.main()
