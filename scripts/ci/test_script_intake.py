from email.message import Message
from io import BytesIO
from pathlib import Path
import re
import sys
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import HTTPHandler, HTTPSHandler, Request
from urllib.response import addinfourl

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import slow_burn_tracker as tracker
import staging_voice_synthetic as voice
from script_intake import decode_json, decode_legacy_json, no_redirect_opener, read_with_overflow
sys.path.pop(0)

class ScriptIntakeTests(unittest.TestCase):

    def test_metrics_readers_match_the_worker_body_limit(self):
        def limit(path, name):
            source = (Path(__file__).resolve().parents[2] / path).read_text()
            match = re.search(rf"\bconst\s+{name}\b[^=;]*=\s*([\d_]+)\s*(\*\s*1024)?\s*;", source)
            self.assertIsNotNone(match, f"Cannot read {name} in {path}")
            return int(match[1]) * (1024 if match[2] else 1)

        cap = limit("wrangler/src/metrics-scrape.ts", "MAX_METRICS_BODY_BYTES")
        self.assertEqual(limit("crates/core/src/metrics.rs", "MAX_SCRAPE_BYTES"), cap,
                         "Match MAX_SCRAPE_BYTES to the Worker's MAX_METRICS_BODY_BYTES")
        samples = (b'two_bot_voice_joins_received_total 7\n'
                   b'two_bot_voice_names_total{outcome="created_with_template"} 4\n')
        body = b"#".ljust(cap - len(samples) - 1) + b"\n" + samples
        url = "https://fixture.invalid"
        for read, expected, error in (
            (tracker.scrape_metrics, body.decode(), tracker.TrackError),
            (voice.metrics_snapshot, (7, {}), voice.BodyTooLarge),
            (voice.metrics_value, 4, voice.BodyTooLarge),
        ):
            with self.subTest(reader=read.__name__), patch("urllib.request.OpenerDirector.open") as send:
                send.return_value = addinfourl(BytesIO(body), {}, url, 200)
                self.assertEqual(read(url, "fixture"), expected)
                send.return_value = addinfourl(BytesIO(body + b"\n"), {}, url, 200)
                with self.assertRaises(error):
                    read(url, "fixture")

    def test_strict_json_rejects_duplicates_bad_numbers_and_malformed_input(self):
        for raw in (r'{"d": [{"k": 1, "\u006b": 2}]}', '[NaN]', '[Infinity]',
                    '[-Infinity]', '[1e999]', '{"k":'):
            with self.subTest(raw=raw), self.assertRaises(ValueError):
                decode_json(raw)
        with self.assertRaises(RecursionError):
            decode_json('{"k": [[0]]}'.encode("utf-16-be"), max_depth=2)
        self.assertEqual(decode_legacy_json('{"k": 0, "k": 1}'), {"k": 1})

    def test_opener_refuses_redirect_without_replaying_request(self):
        url = "http://origin.example/"
        for code in (301, 302, 303, 307, 308):
            response = self.redirect(url, code, "https://other.example/")
            req = Request(url, headers={"Authorization": "Bearer synthetic-fixture"})
            with self.subTest(code=code), patch.object(HTTPHandler, "http_open", return_value=response) as send:
                with self.assertRaises(HTTPError) as caught:
                    no_redirect_opener(use_proxy=False).open(req, timeout=2)
                with caught.exception as error:
                    self.assertEqual(error.code, code)
                    self.assertEqual(error.fp.tell(), 0)
                send.assert_called_once()

    @staticmethod
    def redirect(url, code, target):
        headers = Message()
        if target is not None:
            headers["Location"] = target
        response = addinfourl(BytesIO(b"synthetic body"), headers, url, code)
        response.msg = "redirect"
        return response
