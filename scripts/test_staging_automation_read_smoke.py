"""Offline automation-read-smoke fixtures; stdlib only, no network access."""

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
import staging_automation_read_smoke as smoke  # noqa: E402

STAGING_GUILD = "1545644954272137297"
LIVE_GUILD = "326474832151838730"
OTHER_GUILD = "9999999999999999999"
STAGING_APP = "1469137636663758888"
OTHER_APP = "1111111111111111111"
TOKEN = "RAW_SECRET_SENTINEL_never_disclose_bot_token"
# Both bodies fit BODY_CAP, so the decoder, not the size cap, must refuse them.
DEEP_ARRAY = b"[" * 32768 + b"]" * 32768
DEEP_OBJECT = b'{"":' * 13000 + b"{}" + b"}" * 13000

# Discord command objects always carry the owning application_id.
COMMANDS = [
    {"id": "1549621908675366953", "name": "rank", "type": 1, "application_id": STAGING_APP,
     "guild_id": STAGING_GUILD, "version": "1000000000000000001"},
    {"id": "2000000000000000001", "name": "command-list", "type": 1,
     "application_id": STAGING_APP, "guild_id": STAGING_GUILD, "version": "1000000000000000002"},
    {"id": "2000000000000000002", "name": "schedule-list", "type": 1,
     "application_id": STAGING_APP, "guild_id": STAGING_GUILD, "version": "1000000000000000003"},
    {"id": "2000000000000000003", "name": "feed-list", "type": 1,
     "application_id": STAGING_APP, "guild_id": STAGING_GUILD, "version": "1000000000000000004"},
]

class AutomationReadSmokeTests(unittest.TestCase):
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

    def routes(self, commands=COMMANDS, app=STAGING_APP):
        app_url = f"{smoke.API}/applications/{app}/guilds/{STAGING_GUILD}/commands"
        mapping = {f"{smoke.API}/users/@me": self.body({"id": app, "username": "fixture"}),
                   app_url: self.body(commands)}
        for command in commands:
            mapping[f"{app_url}/{command['id']}"] = self.body(command)
        return mapping

    def run_main(self, guild, routes, token=TOKEN):
        with mock.patch.dict(os.environ, {"DISCORD_STAGING_BOT_TOKEN": token}, clear=True):
            out = io.StringIO()
            with redirect_stdout(out):
                code = smoke.main(["--guild-id", guild, "--evidence", self.evidence],
                                  fetch_fn=self.fetch(routes))
        return code, out.getvalue()

    def run_refused(self, guild, token=TOKEN):
        routes = self.routes()
        code, out = self.run_main(guild, routes, token)
        self.assertEqual(code, 2)
        self.assertEqual(self.requested, [])
        self.assertFalse(Path(self.evidence).exists())
        return out

    def test_live_guild_refuses_before_any_request(self):
        out = self.run_refused(LIVE_GUILD)
        self.assertIn("FAIL guild-fence: refusing: live guild id must never be smoked", out)

    def test_wrong_application_refuses_after_identity_only(self):
        code, out = self.run_main(STAGING_GUILD, self.routes(app=OTHER_APP))
        self.assertEqual(code, 1)
        self.assertEqual(self.requested, [f"{smoke.API}/users/@me"])
        self.assertIn("token is not the staging application", out)

    def test_unauthorized_is_a_fixed_refusal_without_retry(self):
        routes = {f"{smoke.API}/users/@me": (401, b"")}
        code, out = self.run_main(STAGING_GUILD, routes)
        self.assertEqual(code, 1)
        self.assertEqual(self.requested, [f"{smoke.API}/users/@me"])
        self.assertIn("credential refused (401); rotation is an operator decision", out)

    def test_token_never_reaches_stdout_or_evidence(self):
        code, out = self.run_main(STAGING_GUILD, self.routes())
        self.assertEqual(code, 0)
        self.assertNotIn(TOKEN, out)
        self.assertNotIn(TOKEN, Path(self.evidence).read_text())

    def test_deep_json_at_identity_refuses_without_traceback(self):
        for body in (DEEP_ARRAY, DEEP_OBJECT):
            with self.subTest(opener=body[:1]):
                code, out = self.run_main(STAGING_GUILD, {f"{smoke.API}/users/@me": (200, body)})
                self.assertEqual(code, 1)
                self.assertNotIn("Traceback", out)
                self.assertNotIn(body[:8].decode(), out)
                self.assertNotIn(TOKEN, out)
                self.assertEqual([row for row in out.splitlines() if row.startswith("FAIL ")],
                                 ["FAIL interactions: interactions endpoint answered 200 with invalid JSON"])

class BodyCapRefusalTests(unittest.TestCase):
    """Oversized bodies are refused before JSON parsing (M4.42)."""

    def setUp(self):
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

    def padded(self, value, size):
        raw = json.dumps(value).encode()
        self.assertLessEqual(len(raw), size, "fixture must fit the target size")
        return raw + b" " * (size - len(raw))

    def run_main(self, routes):
        with mock.patch.dict(os.environ, {"DISCORD_STAGING_BOT_TOKEN": TOKEN}, clear=True):
            out = io.StringIO()
            with redirect_stdout(out):
                code = smoke.main(["--guild-id", STAGING_GUILD, "--evidence", self.evidence],
                                  fetch_fn=self.fetch(routes))
        return code, out.getvalue()

    def base_routes(self):
        app_url = f"{smoke.API}/applications/{STAGING_APP}/guilds/{STAGING_GUILD}/commands"
        mapping = {f"{smoke.API}/users/@me": (200, json.dumps(
            {"id": STAGING_APP}).encode()),
            app_url: (200, json.dumps(COMMANDS).encode())}
        for command in COMMANDS:
            mapping[f"{app_url}/{command['id']}"] = (200, json.dumps(command).encode())
        return mapping, app_url

    def test_valid_json_padded_past_cap_refuses_before_parsing(self):
        routes, _ = self.base_routes()
        sentinel = "SENTINEL_BODY_automation_padded"
        base = json.dumps({"id": STAGING_APP, "note": sentinel}).encode()
        body = base + b" " * (smoke.BODY_CAP + 1 - len(base))
        self.assertEqual(len(body), smoke.BODY_CAP + 1)
        # Still valid JSON (trailing whitespace): the old parser would accept.
        self.assertEqual(json.loads(body)["note"], sentinel)
        routes[f"{smoke.API}/users/@me"] = (200, body)
        code, out = self.run_main(routes)
        self.assertEqual(code, 1, out)
        self.assertIn("interactions endpoint answered over the body cap", out)
        self.assertNotIn(sentinel, out)
        self.assertNotIn("SENTINEL_BODY", out)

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
