#!/usr/bin/env python3
"""Offline tests for music-deploy.py and the committed production music config."""

import contextlib
import importlib.util
import io
import json
import tomllib
import unittest
import urllib.error
import urllib.request
from unittest import mock
from pathlib import Path

HERE = Path(__file__).parent
spec = importlib.util.spec_from_file_location("music_deploy", HERE / "music-deploy.py")
music = importlib.util.module_from_spec(spec)
spec.loader.exec_module(music)

SHA = "a" * 40
REPO = "TogetherWeOwn/two-bot-next"


def version(tag=SHA, message="music staging run 42", bindings=()):
    return {"id": "v1", "annotations": {"workers/tag": tag, "workers/message": message},
            "resources": {"bindings": list(bindings)}}


def pool(text, kind="plain_text"):
    return {"name": "MUSIC_POOL_SIZE", "type": kind, "text": text}


def run(**overrides):
    base = {"id": 42, "path": ".github/workflows/deploy-music-production.yml@refs/heads/main",
            "event": "workflow_dispatch", "head_branch": "main", "repository": {"full_name": REPO},
            "head_repository": {"full_name": REPO}, "display_title": f"music staging {SHA}",
            "run_attempt": 1, "status": "completed", "conclusion": "success"}
    return base | overrides


class MusicDeployTest(unittest.TestCase):
    def test_single_version_refuses_splits(self):
        self.assertEqual(music.single_version({"versions": [{"version_id": "v1", "percentage": 100}]}), "v1")
        for status in ({}, {"versions": []}, {"versions": [{"version_id": "v1", "percentage": 90}]},
                       {"versions": [{"version_id": "v1", "percentage": 50}, {"version_id": "v2", "percentage": 50}]}):
            with self.subTest(status=status), self.assertRaises(music.Refused):
                music.single_version(status)

    def test_tag_must_match_exact_sha(self):
        self.assertEqual(music.require_tag(version(), SHA), "music staging run 42")
        for bad in (version(tag="b" * 40), version(tag=None), {}):
            with self.subTest(bad=bad), self.assertRaises(music.Refused):
                music.require_tag(bad, SHA)

    def test_uploader_must_be_a_successful_dispatch_of_the_named_action_on_main(self):
        self.assertEqual(music.uploader("music staging run 42", {"staging"}), ("staging", "42"))
        self.assertEqual(music.uploader("music drain run 42", {"production", "drain"}), ("drain", "42"))
        for message in ("", "music production run 42", "music staging run 0", "music staging run 42 x"):
            with self.subTest(message=message), self.assertRaises(music.Refused):
                music.uploader(message, {"staging"})
        with self.assertRaises(music.Refused):
            music.uploader("music staging run 42", {"production", "drain"})
        music.require_run(run(), "staging", "42", SHA, REPO)
        music.require_run(run(display_title=f"music drain {SHA}"), "drain", "42", SHA, REPO)
        music.require_run(run(display_title=f"music production {SHA}", conclusion="failure"), "production", "42", SHA, REPO)
        with self.assertRaises(music.Refused):
            music.require_run(run(display_title=f"music production {SHA}", conclusion="skipped"), "production", "42", SHA, REPO)
        for change in ({"id": 43}, {"path": ".github/workflows/other.yml"}, {"event": "push"},
                       {"head_branch": "feat/x"}, {"head_repository": {"full_name": "fork/two-bot-next"}},
                       {"display_title": f"music production {SHA}"}, {"display_title": f"music staging {'b' * 40}"},
                       {"run_attempt": 2}, {"status": "in_progress"}, {"conclusion": "failure"}):
            with self.subTest(change=change), self.assertRaises(music.Refused):
                music.require_run(run(**change), "staging", "42", SHA, REPO)

    def test_live_pool_fails_closed_on_unreadable_values(self):
        self.assertEqual(music.live_pool(version()), 0)
        self.assertEqual(music.live_pool(version(bindings=[pool("0")])), 0)
        self.assertEqual(music.live_pool(version(bindings=[pool("3")])), 3)
        self.assertIsNone(music.live_pool(version(bindings=[pool(None, "secret_text")])))
        self.assertIsNone(music.live_pool({}))

    def test_production_pool_needs_a_drained_staging(self):
        music.require_handoff(0, None)
        music.require_handoff(3, version(bindings=[pool("0")]))
        music.require_handoff(3, version())
        for staging in (None, version(bindings=[pool("1")]), version(bindings=[pool(None, "secret_text")])):
            with self.subTest(staging=staging), self.assertRaises(music.Refused):
                music.require_handoff(3, staging)

    def test_cli_refuses_a_short_sha_before_reading_cloudflare(self):
        for check in ("live", "promote", "drain"):
            self.assertEqual(music.main([check, "--sha", "abc"]), 1)

    def test_live_binds_this_runs_upload_and_its_pool(self):
        served, music.served = music.served, lambda env: version(message="music production run 7", bindings=[pool("3")])
        try:
            live = ["live", "--sha", SHA, "--run", "music production run 7"]
            self.assertEqual(music.main(live + ["--pool", "3"]), 0)
            self.assertEqual(music.main(live[:3] + ["--run", "music production run 6"]), 1)
            self.assertEqual(music.main(live + ["--pool", "committed"]), 1)  # production commits 1
        finally:
            music.served = served

    def test_qualify_arms_staging_only_while_production_was_never_uploaded(self):
        for committed, absent, code in [(0, True, 0), (0, False, 1), (1, True, 1)]:
            with self.subTest(committed=committed, absent=absent), \
                    mock.patch.object(music, "committed_pool", return_value=committed), \
                    mock.patch.object(music, "production_absent", return_value=absent) as read_production:
                self.assertEqual(music.main(["qualify"]), code)
                self.assertEqual(read_production.call_count, int(committed == 0))

    def test_only_a_structured_404_10007_proves_production_absent(self):
        def answer(status, body):
            def urlopen(request):
                if request.full_url.endswith("/workers/scripts/two-bot-next-production/settings"):
                    return contextlib.nullcontext()
                self.assertIn("/workers/scripts/two-music-production/settings", request.full_url)
                if status == 200:
                    return contextlib.nullcontext()
                raise urllib.error.HTTPError(request.full_url, status, "x", {}, io.BytesIO(body.encode()))
            return urlopen
        env = {"CLOUDFLARE_ACCOUNT_ID": "a" * 32, "CLOUDFLARE_API_TOKEN": "t" * 40}
        cases = [(404, '{"errors":[{"code":10007}]}', True), (200, "{}", False),
                 (404, '{"errors":[{"code":10000}]}', False), (404, '{"errors":[{"code":10007},{"code":1}]}', False)]
        for status, body, expected in cases:
            with self.subTest(status=status, body=body), mock.patch.dict("os.environ", env), \
                    mock.patch.object(music, "_open", answer(status, body)):
                self.assertEqual(music.production_absent(), expected)
        for status, body in [(403, '{"errors":[{"code":10000,"message":"[code: 10007]"}]}'), (404, "not json")]:
            with self.subTest(status=status, body=body), mock.patch.dict("os.environ", env), \
                    mock.patch.object(music, "_open", answer(status, body)), self.assertRaises(music.Refused):
                music.production_absent()
        def other_account(request):
            raise urllib.error.HTTPError(request.full_url, 404, "x", {}, io.BytesIO(b'{"errors":[{"code":10007}]}'))
        with mock.patch.dict("os.environ", env), mock.patch.object(music, "_open", other_account), \
                self.assertRaises(music.Refused):
            music.production_absent()  # no two-bot-next-production here: the wrong account
        for token in ("", "t" * 40 + "\n", "Bearer " + "t" * 40):
            with mock.patch.dict("os.environ", {**env, "CLOUDFLARE_API_TOKEN": token}), self.assertRaises(music.Refused):
                music.production_absent()
        with mock.patch.dict("os.environ", {"CLOUDFLARE_ACCOUNT_ID": "", "CLOUDFLARE_API_TOKEN": ""}), self.assertRaises(music.Refused):
            music.production_absent()

    def test_the_cloudflare_client_never_follows_a_redirect(self):
        request = urllib.request.Request("https://api.cloudflare.com/x", headers={"Authorization": "Bearer t"})
        self.assertIsNone(music._NoRedirect().redirect_request(request, None, 302, "Found", {}, "https://elsewhere.invalid/"))

    def test_followups_requires_served_sha_and_disabled_telemetry(self):
        safe = {"observability": {"enabled": False, "logs": {"enabled": False, "invocation_logs": False},
                                  "traces": {"enabled": False}}}
        env = {"CLOUDFLARE_ACCOUNT_ID": "a" * 32, "CLOUDFLARE_API_TOKEN": "t" * 40}

        def settings(result):
            def open_settings(request):
                self.assertTrue(request.full_url.endswith("/workers/scripts/two-music-followups-staging/settings"))
                return io.BytesIO(json.dumps({"success": True, "result": result}).encode())
            return open_settings

        with mock.patch.dict("os.environ", env), mock.patch.object(music, "served", return_value=version()) as served:
            with mock.patch.object(music, "_open", settings(safe)):
                music.verify_followups("staging", SHA, "music staging run 42")
                served.assert_called_once_with("staging", music.FOLLOWUPS_CONFIG)
                with self.assertRaises(music.Refused):
                    music.verify_followups("staging", "b" * 40, "music staging run 42")
            for unsafe in ({}, {"observability": {"enabled": True}},
                           {"observability": {"enabled": False, "logs": {"enabled": True}}},
                           {"observability": {"enabled": False, "traces": {"enabled": True}}},
                           safe | {"logpush": True}, safe | {"tail_consumers": [{"service": "tail"}]}):
                with self.subTest(settings=unsafe), mock.patch.object(music, "_open", settings(unsafe)), self.assertRaises(music.Refused):
                    music.verify_followups("staging", SHA, "music staging run 42")

    def test_production_config_limits_playback_to_one_player(self):
        config = tomllib.loads((HERE.parent / "music.wrangler.toml").read_text())
        production, staging = config["env"]["production"], config["env"]["staging"]
        self.assertEqual(production["name"], "two-music-production")
        self.assertEqual(music.committed_pool(config, "production"), 1)
        self.assertEqual(production["containers"], [staging["containers"][0] | {"max_instances": 1}])
        self.assertEqual(production["services"], [
            {"binding": "TWO_BOT", "service": "two-bot-next-production", "entrypoint": "MusicCallback"},
            {"binding": "DISCORD_FOLLOWUPS", "service": "two-music-followups-production", "entrypoint": "DiscordFollowups"}])
        self.assertFalse(production["workers_dev"])
        self.assertFalse(production["preview_urls"])
        for key in ("durable_objects", "migrations"):
            self.assertEqual(production[key], staging[key])


if __name__ == "__main__":
    unittest.main()
