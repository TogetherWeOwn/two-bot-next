from dataclasses import dataclass
from email.message import Message
from io import BytesIO
from pathlib import Path
import re
import sys
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import HTTPHandler, Request
from urllib.response import addinfourl

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import slow_burn_tracker as tracker
import staging_voice_synthetic as voice
from script_intake import (
    JsonObject,
    decode_json,
    decode_legacy_json,
    expect_list,
    expect_object,
    no_redirect_opener,
    parse_json,
    require_bool,
    require_field,
    require_int,
    require_list,
    require_nullable_int,
    require_str,
)
sys.path.pop(0)

class ScriptIntakeTests(unittest.TestCase):

    def test_depth_counts_containers_only_outside_strings(self):
        for raw in (r'["[{}]"]', r'["\"[[["]', r'["\\"]', r'{"[":"]"}'):
            with self.subTest(raw=raw):
                parse_json(raw, max_depth=1)
        for raw in (r'["\\", []]', r'["\"[", {}]', r'{"[":[]}'):
            with self.subTest(raw=raw), self.assertRaises(RecursionError):
                parse_json(raw, max_depth=1)

    def test_unfinished_string_is_left_for_the_json_decoder(self):
        for suffix in ("", "\\"):
            with self.subTest(suffix=suffix), self.assertRaises(ValueError):
                parse_json('["' + r'\"[' * 4096 + suffix, max_depth=1)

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

    def test_typed_json_boundary_rejects_missing_nullable_field_like_3580(self):
        @dataclass(frozen=True)
        class LiveSequence:
            table: str
            column: str
            sequence: str
            readable: bool
            last_value: int | None

        def parse_row(raw: object) -> LiveSequence:
            obj = expect_object(raw, label="sequence row")
            return LiveSequence(
                table=require_str(obj, "table", label="sequence row", non_empty=True),
                column=require_str(obj, "column", label="sequence row", non_empty=True),
                sequence=require_str(obj, "sequence", label="sequence row", non_empty=True),
                readable=require_bool(obj, "readable", label="sequence row"),
                last_value=require_nullable_int(obj, "last_value", label="sequence row"),
            )

        rows = expect_list(
            parse_json(
                '[{"table":"music_favorites","column":"id","sequence":"s","readable":true,"last_value":null},'
                '{"table":"music_playlists","column":"id","sequence":"p","readable":true,"last_value":7}]'
            ),
            label="sequences",
        )
        self.assertIsInstance(rows[0], JsonObject)
        self.assertNotIsInstance(rows[0], dict)
        parsed = [parse_row(row) for row in rows]
        self.assertEqual(parsed[0].last_value, None)
        self.assertEqual(parsed[1].last_value, 7)

        missing = parse_json('{"table":"music_favorites","column":"id","sequence":"s","readable":true}')
        self.assertIsInstance(missing, JsonObject)
        self.assertNotIsInstance(missing, dict)
        with self.assertRaisesRegex(ValueError, "sequence row missing required field 'last_value'"):
            parse_row(missing)

        bool_val = parse_json(
            '{"table":"music_favorites","column":"id","sequence":"s","readable":true,"last_value":true}'
        )
        with self.assertRaisesRegex(ValueError, r"sequence row\.last_value must be an integer or null"):
            parse_row(bool_val)

        with self.assertRaisesRegex(ValueError, r"item\.count must be an integer"):
            require_int(expect_object({"count": True}), "count", label="item")

    def test_parse_json_is_runtime_honest_for_nested_rows_widened_helpers_and_legacy_callers(self):
        nested = parse_json('{"outer": {"last_value": null}, "items": [{"id": 1}]}')
        self.assertIsInstance(nested, JsonObject)
        self.assertNotIsInstance(nested, dict)
        outer = require_field(expect_object(nested), "outer")
        self.assertIsInstance(outer, JsonObject)
        self.assertNotIsInstance(outer, dict)
        items = require_list(expect_object(nested), "items")
        self.assertIsInstance(items[0], JsonObject)
        self.assertNotIsInstance(items[0], dict)

        for raw in (r'{"d": [{"k": 1, "\u006b": 2}]}', '[NaN]', '[Infinity]', '[-Infinity]', '[1e999]', '{"k":'):
            with self.subTest(raw=raw), self.assertRaises(ValueError):
                parse_json(raw)
        with self.assertRaises(RecursionError):
            parse_json('{"k": [[0]]}'.encode("utf-16-be"), max_depth=2)

        def widened_helper(row: object) -> int:
            if not isinstance(row, dict) or not isinstance(row["last_value"], int):
                raise ValueError("bad row")
            return row["last_value"]

        with self.assertRaisesRegex(ValueError, "bad row"):
            widened_helper(parse_json("{}"))
        for row in expect_list(parse_json("[{}]")):
            with self.assertRaisesRegex(ValueError, "bad row"):
                widened_helper(row)
        for row in expect_list(decode_json("[{}]")):
            self.assertIsInstance(row, JsonObject)
            with self.assertRaisesRegex(ValueError, "bad row"):
                widened_helper(row)

        legacy = decode_json('{"k": 1}')
        self.assertIsInstance(legacy, dict)
        self.assertEqual(legacy, {"k": 1})
        import subprocess
        probe = subprocess.run(
            [
                sys.executable,
                "-I",
                "-B",
                "-c",
                (
                    f"import sys; sys.path.insert(0, {str(Path(__file__).resolve().parent)!r}); "
                    "import music_gate; "
                    'assert music_gate.strict(\'{"receipt": "ok"}\') == {"receipt": "ok"}'
                ),
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(probe.returncode, 0, probe.stderr)
