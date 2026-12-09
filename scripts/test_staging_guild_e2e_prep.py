"""Offline staging-guild E2E prep fixtures; stdlib only, no network access."""

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_guild_e2e_prep as prep  # noqa: E402

STAGING_GUILD = "1545644954272137297"
LIVE_GUILD = "326474832151838730"
OTHER_GUILD = "9999999999999999999"
STAGING_APP = "1469137636663758888"
OTHER_APP = "1111111111111111111"
TOKEN = "RAW_SECRET_SENTINEL_never_disclose_bot_token"
# Both bodies fit BODY_CAP, so the decoder, not the size cap, must refuse them.
DEEP_ARRAY = b"[" * 32768 + b"]" * 32768
DEEP_OBJECT = b'{"":' * 13000 + b"{}" + b"}" * 13000

class PrepTests(unittest.TestCase):
    def setUp(self):
        # Any real HTTP is a test failure: the skeleton only gets fixture
        # fetches here (it has no network code of its own).
        guard = mock.patch("urllib.request.OpenerDirector.open",
                           side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        self.requested = []
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.evidence = str(Path(tmp.name) / "evidence.json")

    def counting(self, fetch_fn):
        def fetch(url):
            self.requested.append(url)
            return fetch_fn(url)
        return fetch

    def run_main(self, guild, fetch_fn, token=TOKEN):
        self.requested = []
        env = {"DISCORD_STAGING_BOT_TOKEN": token,
               "DISCORD_STAGING_GUILD_ID": "env-guild-never-used-by-flag-runs"}
        with mock.patch.dict(os.environ, env, clear=True):
            out = io.StringIO()
            with redirect_stdout(out):
                code = prep.main(["--guild-id", guild, "--mock",
                                  "--evidence", self.evidence],
                                 fetch_fn=self.counting(fetch_fn))
        return code, out.getvalue()

    def run_refused(self, guild):
        code, out = self.run_main(guild, prep.fixture_fetch())
        self.assertEqual(code, 2)
        self.assertEqual(self.requested, [])
        self.assertFalse(Path(self.evidence).exists())
        return out

    def routes(self, commands, app=STAGING_APP):
        app_url = f"{prep.API}/applications/{app}/guilds/{STAGING_GUILD}/commands"
        mapping = {f"{prep.API}/users/@me":
                   (200, json.dumps({"id": app, "username": "fixture"}).encode()),
                   app_url: (200, json.dumps(commands).encode())}
        for command in commands:
            mapping[f"{app_url}/{command['id']}"] = (
                200, json.dumps(command).encode())
        return mapping

    def strict_fetch(self, routes):
        def fetch(url):
            if url not in routes:
                raise AssertionError(f"unexpected offline fixture route: {url}")
            return routes[url]
        return fetch

    def assert_no_detail_reads(self):
        app_url = f"{prep.API}/applications/{STAGING_APP}/guilds/{STAGING_GUILD}/commands"
        self.assertEqual(self.requested, [f"{prep.API}/users/@me", app_url])

    def test_wrong_guild_scope_refuses_at_list_and_detail(self):
        hostile = STAGING_GUILD + "?WRONG_GUILD_SENTINEL_never_echo"
        app_url = f"{prep.API}/applications/{STAGING_APP}/guilds/{STAGING_GUILD}/commands"
        for stage in ("list", "detail"):
            for value in (OTHER_GUILD, "0", hostile, None, True):
                with self.subTest(stage=stage, value=value):
                    commands = [dict(c) for c in prep.fixture_commands()]
                    if stage == "list":
                        commands[0]["guild_id"] = value
                    routes = self.routes(commands)
                    if stage == "detail":
                        routes[f"{app_url}/{commands[0]['id']}"] = (
                            200, json.dumps(
                                dict(commands[0], guild_id=value)).encode())
                    code, out = self.run_main(
                        STAGING_GUILD, self.strict_fetch(routes))
                    self.assertEqual(code, 1)
                    if stage == "list":
                        self.assertIn("FAIL rank: registered entry is not scoped"
                                      " to the staging guild", out)
                        self.assert_no_detail_reads()
                    else:
                        self.assertIn("FAIL rank: command resource is not scoped"
                                      " to the staging guild", out)
                    self.assertNotIn("WRONG_GUILD_SENTINEL", out)

    def test_non_ascii_digit_ids_refuse_before_every_detail_request(self):
        # U+FF11 FULLWIDTH DIGIT ONE, U+0661 ARABIC-INDIC DIGIT ONE: int()
        # parses both, so only the ASCII-only admission regex can refuse them.
        # The single-char values pin the first class; the mixed "1" + U+0661
        # value (int() parses it as 11) pins the rest class too.
        for value in ("１", "١", "1١"):
            with self.subTest(value=value):
                commands = [dict(c) for c in prep.fixture_commands()]
                commands[0]["id"] = value
                code, out = self.run_main(
                    STAGING_GUILD, self.strict_fetch(self.routes(commands)))
                self.assertEqual(code, 1)
                self.assertIn(
                    "FAIL rank: registered entry carries no valid command id", out)
                self.assert_no_detail_reads()

if __name__ == "__main__":
    unittest.main()
