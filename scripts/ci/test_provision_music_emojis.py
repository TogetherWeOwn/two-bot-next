"""Use a fake Discord application inventory to exercise emoji provisioning."""

import base64
import io
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
from urllib.error import HTTPError

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import provision_music_emojis as emojis

APP = "1234"
PATH = f"/applications/{APP}/emojis"
PNG = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x80\x00\x00\x00\x80"
GIF = b"GIF89a\x80\x00\x80\x00"


class MusicEmojiProvisioningTests(unittest.TestCase):
    def setUp(self):
        self.records = {
            name: {"name": name, "id": str(index), "animated": name == emojis.ANIMATED}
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
            self.records[name] = {"name": name, "id": str(99 + len(self.posts)),
                                  "animated": name == emojis.ANIMATED}
            return self.records[name]
        return {"items": list(self.records.values())}

    def test_creates_only_missing_assets_then_reuses_inventory(self):
        del self.records["nt_favorite"], self.records[emojis.ANIMATED]
        with tempfile.TemporaryDirectory() as directory:
            assets = Path(directory)
            (assets / "nt_favorite.png").write_bytes(PNG)
            (assets / "nt_playing.gif").write_bytes(GIF)
            result = emojis.provision(APP, self.discord, assets)
            self.assertEqual(emojis.provision(APP, self.discord, assets), result)
        self.assertEqual(self.posts, [
            {"name": "nt_favorite", "image": f"data:image/png;base64,{base64.b64encode(PNG).decode()}"},
            {"name": "nt_playing", "image": f"data:image/gif;base64,{base64.b64encode(GIF).decode()}"},
        ])
        self.assertEqual(set(result[APP]), set(emojis.ASSETS))
        self.assertEqual(result[APP]["nt_previous"], {"id": "1", "animated": False})
        self.assertEqual(result[APP]["nt_playing"], {"id": "101", "animated": True})

    def test_verify_only_reports_missing_without_creating(self):
        del self.records["nt_favorite"]
        with self.assertRaisesRegex(emojis.ProvisionError, "Missing application emojis: nt_favorite"):
            emojis.provision(APP, self.discord)
        self.assertEqual(self.posts, [])

    def test_checked_in_assets_are_ready_for_each_application(self):
        assets = Path(__file__).resolve().parents[2] / "assets" / "music-emojis"
        expected = {f"{name}.{'gif' if name == emojis.ANIMATED else 'png'}" for name in emojis.ASSETS}
        self.assertEqual({path.name for path in assets.iterdir() if path.suffix in {".gif", ".png"}}, expected)
        self.records.clear()
        self.assertEqual(set(emojis.provision(APP, self.discord, assets)[APP]), set(emojis.ASSETS))
        for post in self.posts:
            data = base64.b64decode(post["image"].split(",", 1)[1], validate=True)
            suffix = "gif" if post["name"] == emojis.ANIMATED else "png"
            self.assertEqual(data, (assets / f"{post['name']}.{suffix}").read_bytes())

    def test_invalid_assets_are_refused_before_any_upload(self):
        del self.records["nt_favorite"], self.records[emojis.ANIMATED]
        with tempfile.TemporaryDirectory() as directory:
            assets = Path(directory)
            (assets / "nt_favorite.png").write_bytes(PNG)
            (assets / "nt_playing.gif").write_bytes(b"GIF89a\x01\x00\x01\x00")
            with self.assertRaisesRegex(emojis.ProvisionError, "nt_playing.gif must be"):
                emojis.provision(APP, self.discord, assets)
        self.assertEqual(self.posts, [])

    def test_wrong_app_and_duplicate_names_are_refused(self):
        other_app = Mock(return_value={"id": "4321"})
        with self.assertRaisesRegex(emojis.ProvisionError, "different application"):
            emojis.provision(APP, other_app)
        other_app.assert_called_once_with("/applications/@me")

        favorite = self.records["nt_favorite"]
        duplicate = Mock(side_effect=[{"id": APP}, {"items": [favorite, {**favorite, "id": "99"}]}])
        with self.assertRaisesRegex(emojis.ProvisionError, "multiple application emojis named nt_favorite"):
            emojis.provision(APP, duplicate)
        self.assertEqual(duplicate.call_count, 2)

    def test_inventory_must_confirm_the_created_id(self):
        created = self.records.pop("nt_favorite")
        before = {"items": list(self.records.values())}
        after = {"items": [*self.records.values(), {**created, "id": "99"}]}
        discord = Mock(side_effect=[{"id": APP}, before, created, after])
        with tempfile.TemporaryDirectory() as directory:
            assets = Path(directory)
            (assets / "nt_favorite.png").write_bytes(PNG)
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
