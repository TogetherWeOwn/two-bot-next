"""Offline staging voice-smoke fixtures; stdlib only, no network access."""

import http.server
import io
import json
import os
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_voice_smoke as smoke  # noqa: E402

STAGING_GUILD = "1545644954272137297"
LIVE_GUILD = "326474832151838730"
OTHER_GUILD = "9999999999999999999"
STAGING_APP = "1469137636663758888"
OTHER_APP = "1111111111111111111"
TOKEN = "RAW_SECRET_SENTINEL_never_disclose_bot_token"
WORKER_URL = "https://two-bot-next-staging.5150.workers.dev"
# Both bodies fit BODY_CAP, so the decoder, not the size cap, must refuse them.
DEEP_ARRAY = b"[" * 32768 + b"]" * 32768
DEEP_OBJECT = b'{"":' * 13000 + b"{}" + b"}" * 13000
HEALTH_OK = json.dumps({"status": "ok"}).encode()

def entry(index, name, **overrides):
    base = {"id": f"{3000000000000000000 + index}", "name": name, "type": 1,
            "guild_id": STAGING_GUILD, "version": f"{4000000000000000000 + index}",
            "options": list(smoke.MOCK_OPTIONS.get(name, []))}
    base.update(overrides)
    return base

def command_list(names):
    return [entry(index, name) for index, name in enumerate(names)]

FULL_NAMES = ["rank", *smoke.VOICE_COMMANDS, *smoke.EXTENDED_COMMANDS]

class VoiceSmokeTests(unittest.TestCase):
    def setUp(self):
        # Any real HTTP is a test failure: the smoke only gets fake fetches here.
        guard = mock.patch.object(smoke.urllib.request.OpenerDirector, "open",
                                  side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        self.requested = []
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.evidence = str(Path(tmp.name) / "evidence.json")

    def fetch(self, routes):
        def fake(url):
            self.requested.append(url)
            if url not in routes:
                raise AssertionError(f"unexpected offline fixture route: {url}")
            response = routes[url]
            if isinstance(response, Exception):
                raise response
            return response
        return fake

    def body(self, value):
        return 200, json.dumps(value).encode()

    def routes(self, commands, app=STAGING_APP):
        app_url = f"{smoke.API}/applications/{app}/guilds/{STAGING_GUILD}/commands"
        mapping = {f"{smoke.API}/users/@me": self.body({"id": app, "username": "fixture"}),
                   app_url: self.body(commands)}
        for command in commands:
            mapping[f"{app_url}/{command['id']}"] = self.body(command)
        return mapping

    def run_main(self, argv, routes, token=TOKEN, worker_fetch=None):
        self.requested = []
        with mock.patch.dict(os.environ, {"DISCORD_STAGING_BOT_TOKEN": token}, clear=True):
            out = io.StringIO()
            with redirect_stdout(out):
                code = smoke.main(argv + ["--evidence", self.evidence],
                                  fetch_fn=self.fetch(routes), worker_fetch=worker_fetch)
        return code, out.getvalue()

    def read_evidence(self):
        with open(self.evidence, encoding="utf-8") as handle:
            return json.load(handle)

    def naming_fixture(self):
        occupied = "Fixture owner"
        empty = "Open seat"
        return {"occupied_name": occupied, "empty_name": empty, "readbacks": [
            {"room_id": "3000000000000000001", "observed_at_ms": 1000,
             "humans": 2, "name": occupied},
            {"room_id": "3000000000000000001", "observed_at_ms": 2000,
             "humans": 0, "name": empty},
            {"room_id": "3000000000000000001", "observed_at_ms": 3000,
             "humans": 1, "name": occupied},
        ]}

    def run_naming(self, raw):
        source = Path(self.evidence).with_name("observations.json")
        source.write_bytes(raw)
        worker = mock.Mock(side_effect=AssertionError("unexpected Worker request"))
        code, out = self.run_main(["--naming-observations", str(source),
                                   "--staging-url", WORKER_URL], {}, worker_fetch=worker)
        worker.assert_not_called()
        self.assertEqual(self.requested, [])
        return code, out, self.read_evidence()

    def assert_naming_verdicts(self, evidence, result, empty, occupied):
        self.assertEqual(evidence["result"], result)
        self.assertEqual({row["check"]: row["verdict"] for row in evidence["checks"]}, {
            "empty-room-rename": empty, "occupied-room-return": occupied,
        })

    def test_naming_receipt_cannot_overwrite_its_source(self):
        source = Path(self.evidence).with_name("observations.json")
        original = json.dumps(self.naming_fixture())
        source.write_text(original, encoding="utf-8")
        os.link(source, self.evidence)
        code, out = self.run_main(["--naming-observations", str(source)], {})
        self.assertEqual(code, 1)
        self.assertIn("observation and receipt paths must differ", out)
        self.assertEqual(source.read_text(encoding="utf-8"), original)

    def test_live_guild_refuses_before_any_request(self):
        code, out = self.run_main(["--guild-id", LIVE_GUILD, "--staging-url", ""],
                                  self.routes(command_list(FULL_NAMES)))
        self.assertEqual(code, 2)
        self.assertEqual(self.requested, [])
        self.assertFalse(Path(self.evidence).exists())
        self.assertIn("FAIL guild-fence: refusing: live guild id must never be smoked", out)

    def test_worker_origin_fence_refuses_production_before_any_request(self):
        code, out = self.run_main(
            ["--guild-id", STAGING_GUILD, "--staging-url", "https://two-bot-next.5150.workers.dev"],
            self.routes(command_list(FULL_NAMES)))
        self.assertEqual(code, 2)
        self.assertEqual(self.requested, [])
        self.assertIn("FAIL worker-origin: refusing:", out)

    def assert_no_detail_reads(self):
        app_url = f"{smoke.API}/applications/{STAGING_APP}/guilds/{STAGING_GUILD}/commands"
        self.assertEqual(self.requested, [f"{smoke.API}/users/@me", app_url])

    def test_wrong_guild_scope_refuses_at_list_and_detail(self):
        hostile = STAGING_GUILD + "?WRONG_GUILD_SENTINEL_never_echo"
        for stage in ("list", "detail"):
            for value in (OTHER_GUILD, "0", hostile, None, True):
                with self.subTest(stage=stage, value=value):
                    commands = command_list(FULL_NAMES)
                    if stage == "list":
                        commands[0]["guild_id"] = value
                    routes = self.routes(commands)
                    if stage == "detail":
                        app_url = (f"{smoke.API}/applications/{STAGING_APP}/guilds/"
                                   f"{STAGING_GUILD}/commands")
                        routes[f"{app_url}/{commands[0]['id']}"] = self.body(
                            dict(commands[0], guild_id=value))
                    code, out = self.run_main(
                        ["--guild-id", STAGING_GUILD, "--staging-url", ""], routes)
                    self.assertEqual(code, 1)
                    if stage == "list":
                        self.assertIn("FAIL rank: registered entry is not scoped"
                                      " to the staging guild", out)
                        self.assert_no_detail_reads()
                    else:
                        self.assertIn("FAIL rank: command resource is not scoped"
                                      " to the staging guild", out)
                    self.assertNotIn("WRONG_GUILD_SENTINEL", out)

    def test_evidence_carries_no_secret_or_credential(self):
        code, _ = self.run_main(["--guild-id", STAGING_GUILD, "--staging-url", ""],
                                self.routes(command_list(FULL_NAMES)))
        self.assertEqual(code, 0)
        raw = Path(self.evidence).read_text()
        for token in ("Bot ", "Bearer", "BEGIN ", "DISCORD_STAGING_BOT_TOKEN", TOKEN):
            self.assertNotIn(token, raw)

    def assert_one_refusal(self, code, out, body, line):
        self.assertEqual(code, 1)
        self.assertNotIn("Traceback", out)
        self.assertNotIn(body[:8].decode(), out)
        self.assertNotIn(TOKEN, out)
        self.assertEqual([row for row in out.splitlines() if row.startswith("FAIL ")], [line])

class WorkerReadyzDuplicateTests(unittest.TestCase):
    def report(self, *pairs):
        return {"components": [[name, value] for name, value in pairs]}

    def assert_rejected(self, status, pairs):
        with self.assertRaisesRegex(smoke.SmokeError, "repeats a component name"):
            smoke.parse_worker_readyz(status, self.report(*pairs))

    def test_down_then_ready_rejected(self):
        self.assert_rejected(200, [("process", "ready"), ("gateway", "down"),
                                   ("gateway", "ready")])

class _Loopback:
    """Isolated 127.0.0.1 server that records every request it receives."""

    def __init__(self, handler_for):
        self.hits = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                outer.hits.append((self.path, self.headers.get("Authorization")))
                status, headers, body = handler_for(self.path)
                self.send_response(status)
                for key, value in headers.items():
                    self.send_header(key, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        self.server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.base = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()

class RedirectTransportTests(unittest.TestCase):
    """Real opener and handlers against loopback: no redirect is ever followed."""

    def setUp(self):
        env = mock.patch.dict(os.environ, {"NO_PROXY": "*", "no_proxy": "*"})
        env.start()
        self.addCleanup(env.stop)
        for name in ("HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"):
            os.environ.pop(name, None)

    def serve(self, handler_for):
        server = _Loopback(handler_for)
        self.addCleanup(server.close)
        return server

    def test_every_redirect_status_is_refused_with_zero_follow_ups(self):
        for status in (301, 302, 303, 307, 308):
            for cross_origin in (False, True):
                with self.subTest(status=status, cross_origin=cross_origin):
                    destination = self.serve(lambda path: (200, {}, b"LEAKED_DESTINATION_BODY"))
                    target = (destination.base if cross_origin else "") + "/second"
                    origin = None

                    def route(path, status=status, target=target):
                        if path == "/first":
                            return status, {"Location": origin.base + target
                                            if not target.startswith("http") else target}, \
                                b"REDIRECT_BODY_SENTINEL"
                        return 200, {}, b"{}"

                    origin = self.serve(route)
                    with self.assertRaises(smoke.SmokeError) as raised:
                        smoke.make_fetch(TOKEN)(origin.base + "/first")
                    self.assertEqual([path for path, _ in origin.hits], ["/first"])
                    self.assertEqual(destination.hits, [])
                    text = str(raised.exception)
                    self.assertEqual(
                        text, "refusing: authenticated read answered a redirect (not followed)")
                    for secret in (TOKEN, "REDIRECT_BODY_SENTINEL", "/second",
                                   "127.0.0.1", "LEAKED_DESTINATION_BODY"):
                        self.assertNotIn(secret, text)

if __name__ == "__main__":
    unittest.main()
