"""Use a fake Discord application inventory to exercise emoji provisioning."""

import base64
import io
import json
from pathlib import Path
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import Mock, patch
from urllib.error import HTTPError

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import provision_music_emojis as emojis

APP = "1234"
PATH = f"/applications/{APP}/emojis"
PNG = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x80\x00\x00\x00\x80"


class MusicEmojiProvisioningTests(unittest.TestCase):
    def setUp(self):
        self.records = {
            name: {"name": name, "id": str(index), "animated": False}
            for index, name in enumerate(emojis.ASSETS, start=1)
        }
        self.posts = []

    def discord(self, path, body=None):
        if path == "/applications/@me" and body is None:
            return {"id": APP}
        self.assertEqual(path, PATH)
        if body is not None:
            name = body["name"]
            self.assertNotIn(name, self.records)
            self.posts.append(body)
            self.records[name] = {"name": name, "id": str(99 + len(self.posts)), "animated": False}
            return self.records[name]
        return {"items": list(self.records.values())}

    def test_creates_only_missing_assets_then_reuses_inventory(self):
        del self.records["Lyrics"], self.records["NowPlaying"]
        with tempfile.TemporaryDirectory() as directory:
            assets = Path(directory)
            (assets / "Lyrics.png").write_bytes(PNG)
            (assets / "NowPlaying.png").write_bytes(PNG)
            result = emojis.provision(APP, self.discord, assets)
            self.assertEqual(emojis.provision(APP, self.discord, assets), result)
        image = f"data:image/png;base64,{base64.b64encode(PNG).decode()}"
        self.assertEqual(self.posts, [{"name": "Lyrics", "image": image}, {"name": "NowPlaying", "image": image}])
        self.assertEqual(set(result[APP]), set(emojis.ASSETS))
        self.assertEqual(result[APP]["AddSong"], "1")
        self.assertEqual(result[APP]["NowPlaying"], "101")

    def test_verify_only_reports_missing_without_creating(self):
        del self.records["Lyrics"]
        with self.assertRaisesRegex(emojis.ProvisionError, "Missing application emojis: Lyrics"):
            emojis.provision(APP, self.discord)
        self.assertEqual(self.posts, [])

    def test_checked_in_assets_are_ready_for_each_application(self):
        assets = Path(__file__).resolve().parents[2] / "assets" / "music-emojis"
        self.assertEqual({path.name for path in assets.iterdir()}, {f"{name}.png" for name in emojis.ASSETS})
        for name in emojis.ASSETS:
            self.assertRegex(name, r"^[A-Za-z0-9_]{2,32}$")
        self.records.clear()
        self.assertEqual(set(emojis.provision(APP, self.discord, assets)[APP]), set(emojis.ASSETS))
        for post in self.posts:
            data = base64.b64decode(post["image"].split(",", 1)[1], validate=True)
            self.assertEqual(data, (assets / f"{post['name']}.png").read_bytes())

    def test_committed_map_has_every_icon_for_each_application_within_the_variable_limit(self):
        config = Path(__file__).resolve().parents[2] / "wrangler" / "music.wrangler.toml"
        raw = tomllib.loads(config.read_text(encoding="utf-8"))["env"]["production"]["vars"]["MUSIC_APPLICATION_EMOJIS"]
        # Cloudflare caps one variable at 5 KB.
        self.assertLessEqual(len(raw.encode()), 5000)
        inventories = json.loads(raw)
        self.assertEqual(len(inventories), 3)
        for application, inventory in inventories.items():
            self.assertTrue(emojis.snowflake(application))
            self.assertEqual(set(inventory), set(emojis.ASSETS), application)
            self.assertTrue(all(emojis.snowflake(id) for id in inventory.values()), application)

    def test_invalid_assets_are_refused_before_any_upload(self):
        del self.records["Lyrics"], self.records["NowPlaying"]
        with tempfile.TemporaryDirectory() as directory:
            assets = Path(directory)
            (assets / "Lyrics.png").write_bytes(PNG)
            (assets / "NowPlaying.png").write_bytes(PNG[:-4] + b"\x00\x00\x00\x01")
            with self.assertRaisesRegex(emojis.ProvisionError, "NowPlaying.png must be"):
                emojis.provision(APP, self.discord, assets)
        self.assertEqual(self.posts, [])

    def test_wrong_app_and_duplicate_names_are_refused(self):
        other_app = Mock(return_value={"id": "4321"})
        with self.assertRaisesRegex(emojis.ProvisionError, "different application"):
            emojis.provision(APP, other_app)
        other_app.assert_called_once_with("/applications/@me")

        favorite = self.records["Lyrics"]
        duplicate = Mock(side_effect=[{"id": APP}, {"items": [favorite, {**favorite, "id": "99"}]}])
        with self.assertRaisesRegex(emojis.ProvisionError, "multiple application emojis named Lyrics"):
            emojis.provision(APP, duplicate)
        self.assertEqual(duplicate.call_count, 2)

    def test_inventory_must_confirm_the_created_id(self):
        created = self.records.pop("Lyrics")
        before = {"items": list(self.records.values())}
        after = {"items": [*self.records.values(), {**created, "id": "99"}]}
        discord = Mock(side_effect=[{"id": APP}, before, created, after])
        with tempfile.TemporaryDirectory() as directory:
            assets = Path(directory)
            (assets / "Lyrics.png").write_bytes(PNG)
            with self.assertRaisesRegex(emojis.ProvisionError, "final emoji inventory differs"):
                emojis.provision(APP, discord, assets)

    def test_http_error_body_is_never_read_or_reported(self):
        class UnreadableBody(io.BytesIO):
            def read(self, *args):
                raise AssertionError("read a Discord error body")

        body = UnreadableBody(b"private Discord response")
        http_error = HTTPError(f"{emojis.DISCORD_API}/applications/@me", 302, "Redirect", {}, body)
        with patch.object(emojis, "no_redirect_opener") as opener:
            opener.return_value.open.side_effect = http_error
            request = emojis.discord_request("test-token")
            with self.assertRaisesRegex(emojis.ProvisionError, "^Discord returned HTTP 302\\.$"):
                request("/applications/@me")
            opener.assert_called_once_with(use_proxy=False)
            sent = opener.return_value.open.call_args.args[0]
            self.assertEqual(sent.full_url, f"{emojis.DISCORD_API}/applications/@me")
            self.assertEqual(sent.get_header("Authorization"), "Bot test-token")
            self.assertTrue(body.closed)


if __name__ == "__main__":
    unittest.main()
