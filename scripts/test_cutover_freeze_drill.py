"""Offline cutover freeze-drill harness checks; stdlib only, no network access."""

import copy
import http.server
import io
import json
import os
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stdout
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cutover_freeze_drill as drill  # noqa: E402

STAGING_GUILD = "1545644954272137297"
LIVE_GUILD = "326474832151838730"
OTHER_GUILD = "9999999999999999999"
TOKEN = "RAW_SECRET_SENTINEL_never_disclose_bot_token"
REASON = "cutover freeze rehearsal (staging only)"

class DrillTests(unittest.TestCase):
    def setUp(self):
        # Any real HTTP is a test failure: the harness only gets the mock
        # transport or an injected double here, never live network.
        guard = mock.patch("urllib.request.OpenerDirector.open",
                           side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.evidence = str(Path(tmp.name) / "evidence.json")

    def run_mock_main(self, *argv):
        env = {"DISCORD_STAGING_BOT_TOKEN": TOKEN,
               "DISCORD_STAGING_GUILD_ID": "env-guild-never-used-by-flag-runs"}
        with mock.patch.dict(os.environ, env, clear=True):
            out = io.StringIO()
            with redirect_stdout(out):
                code = drill.main(list(argv) + ["--evidence", self.evidence])
        return code, out.getvalue()

    def test_live_guild_refuses_before_any_request(self):
        requested = []
        call = drill.mock_transport()

        def counting(op, **kw):
            requested.append(op)
            return call(op, **kw)

        with self.assertRaises(drill.DrillError) as ctx:
            drill.run_drill(LIVE_GUILD, "chan", REASON, counting)
        self.assertEqual(requested, [])
        self.assertIn("live guild", str(ctx.exception))

    def test_missing_ping_surface_fails_and_restores(self):
        call = drill.mock_transport()
        call.state["commands"] = [{"id": "2", "name": "rank"}]
        outcome = drill.run_drill(STAGING_GUILD, "mock-drill-channel", REASON, call)
        self.assertEqual(outcome["result"], "fail")
        failed = [s for s in outcome["steps"] if s["result"] == "fail"]
        self.assertEqual([s["name"] for s in failed], ["command-surface-verify"])
        # Best-effort restore ran: the channel is back to baseline.
        self.assertEqual(call.state["channel"]["rate_limit_per_user"], 0)
        self.assertEqual(call.state["channel"]["permission_overwrites"], [])
        self.assertEqual(call.state["notices"], {})

    def test_cli_mock_run_writes_allowlisted_evidence(self):
        code, out = self.run_mock_main("--mock", "--guild-id", STAGING_GUILD,
                                       "--run-id", "drill-test-001")
        self.assertEqual(code, 0, out)
        self.assertIn("9/9 steps passed (mock-local-fixtures)", out)
        receipt = json.loads(Path(self.evidence).read_text())
        self.assertEqual(receipt["run_id"], "drill-test-001")
        self.assertEqual(receipt["guild_id"], STAGING_GUILD)
        self.assertEqual(receipt["transport"], "mock-local-fixtures")
        self.assertEqual(receipt["result"], "pass")
        self.assertTrue(receipt["restore"]["restored"])
        blob = json.dumps(receipt)
        self.assertNotIn(TOKEN, blob)
        self.assertNotIn("DISCORD_STAGING_BOT_TOKEN", blob)

CHANNEL = "1000000000000000002"
CHANNEL_PATH = f"/api/v10/channels/{CHANNEL}"
MESSAGES_PATH = f"{CHANNEL_PATH}/messages"
OVERWRITE_PATH = f"{CHANNEL_PATH}/permissions/{STAGING_GUILD}"
NOTICE_ID = "9000000000000000001"
NOTICE_PATH = f"{MESSAGES_PATH}/{NOTICE_ID}"
COMMANDS_PATH = (f"/api/v10/applications/{drill.STAGING_APPLICATION_ID}"
                 f"/guilds/{STAGING_GUILD}/commands")
CHANNEL_JSON = {"id": CHANNEL, "guild_id": STAGING_GUILD, "name": "cutover-drill",
                "rate_limit_per_user": 0, "permission_overwrites": []}
REMOTE_SENTINEL = "REMOTE_BODY_SENTINEL"

def discord_routes(overrides):
    routes = {
        ("GET", CHANNEL_PATH): (200, {}, json.dumps(CHANNEL_JSON).encode()),
        ("POST", MESSAGES_PATH): (200, {}, json.dumps({"id": NOTICE_ID}).encode()),
        ("PATCH", CHANNEL_PATH): (200, {}, json.dumps(CHANNEL_JSON).encode()),
        ("PUT", OVERWRITE_PATH): (204, {}, b""),
        ("DELETE", OVERWRITE_PATH): (204, {}, b""),
        ("DELETE", NOTICE_PATH): (204, {}, b""),
        ("GET", NOTICE_PATH): (404, {}, json.dumps(
            {"code": 10008, "message": "Unknown Message"}).encode()),
        ("GET", COMMANDS_PATH): (200, {}, json.dumps([{"id": "1", "name": "ping"}]).encode()),
    }
    routes.update(overrides)
    return routes

class LoopbackDiscord:
    """127.0.0.1 stand-in for Discord: stateful channel/notice, canned commands.

    Acknowledged channel and notice writes apply to `channel`/`notices` so the
    harness's independent GET readbacks observe them; an explicit override in
    `routes` still wins so malformed-reply cases keep their canned bodies.
    Every hit is recorded with its Authorization header.
    """

    def __init__(self):
        self.routes = {}
        self.hits = []
        self.channel = copy.deepcopy(CHANNEL_JSON)
        self.notices = {}
        self._defaults = discord_routes({})
        fixture = self

        class Handler(BaseHTTPRequestHandler):
            def serve(self):
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b""
                try:
                    payload = json.loads(raw) if raw else None
                except (ValueError, RecursionError):
                    payload = None
                fixture.hits.append((self.command, self.path, self.headers.get("Authorization")))
                key = (self.command, self.path)
                override = fixture.routes.get(key)
                if override is not None and override != fixture._defaults.get(key):
                    status, headers, body = override
                else:
                    status, headers, body = fixture.stateful(key, payload)
                self.send_response(status)
                for name, value in headers.items():
                    self.send_header(name, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = serve

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def stateful(self, key, payload):
        """Apply acknowledged writes; GETs observe the current fixture state."""
        method, path = key
        if key == ("GET", CHANNEL_PATH):
            return 200, {}, json.dumps(self.channel).encode()
        if key == ("PATCH", CHANNEL_PATH):
            seconds = (payload or {}).get("rate_limit_per_user")
            if isinstance(seconds, int):
                self.channel["rate_limit_per_user"] = seconds
            return 200, {}, json.dumps(self.channel).encode()
        if key == ("PUT", OVERWRITE_PATH):
            rows = [r for r in self.channel["permission_overwrites"]
                    if r.get("id") != STAGING_GUILD]
            rows.append({"id": STAGING_GUILD, "type": 0,
                         "allow": (payload or {}).get("allow", "0"),
                         "deny": (payload or {}).get("deny", "0")})
            self.channel["permission_overwrites"] = rows
            return 204, {}, b""
        if key == ("DELETE", OVERWRITE_PATH):
            self.channel["permission_overwrites"] = [
                r for r in self.channel["permission_overwrites"]
                if r.get("id") != STAGING_GUILD]
            return 204, {}, b""
        if key == ("POST", MESSAGES_PATH):
            self.notices[NOTICE_ID] = {"id": NOTICE_ID, "channel_id": CHANNEL}
            return 200, {}, json.dumps({"id": NOTICE_ID}).encode()
        if key == ("DELETE", NOTICE_PATH):
            self.notices.pop(NOTICE_ID, None)
            return 204, {}, b""
        if key == ("GET", NOTICE_PATH):
            if NOTICE_ID in self.notices:
                return 200, {}, json.dumps(self.notices[NOTICE_ID]).encode()
            return self._defaults[("GET", NOTICE_PATH)]
        if key in self.routes:
            return self.routes[key]
        return 404, {}, b""

    def close(self):
        self.server.shutdown()
        self.server.server_close()

class LiveTransportTests(unittest.TestCase):
    def setUp(self):
        self.origin = LoopbackDiscord()
        self.elsewhere = LoopbackDiscord()
        self.addCleanup(self.origin.close)
        self.addCleanup(self.elsewhere.close)
        self.origin.routes = discord_routes({})
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.evidence = str(Path(tmp.name) / "evidence.json")
        for patcher in (mock.patch.dict(os.environ, {"no_proxy": "127.0.0.1"}),
                        mock.patch.object(drill, "API", self.origin.base + "/api/v10")):
            patcher.start()
            self.addCleanup(patcher.stop)

    def test_every_redirect_status_stops_at_the_first_reply(self):
        call = drill.live_transport(TOKEN)
        ops = (("get_channel", {"channel_id": CHANNEL}, "GET", CHANNEL_PATH),
               ("post_notice", {"channel_id": CHANNEL, "content": "x"}, "POST", MESSAGES_PATH),
               ("patch_overwrite", {"channel_id": CHANNEL, "guild_id": STAGING_GUILD,
                                    "allow": "0", "deny": "0"}, "PUT", OVERWRITE_PATH))
        for op, kwargs, method, path in ops:
            for status in drill.REDIRECT_STATUSES:
                for same_origin in (False, True):
                    with self.subTest(op=op, status=status, same_origin=same_origin):
                        location = (f"{self.origin.base}/api/v10/elsewhere" if same_origin
                                    else f"{self.elsewhere.base}/stolen")
                        self.origin.routes = {(method, path): (
                            status, {"Location": location}, REMOTE_SENTINEL.encode())}
                        self.origin.hits.clear()
                        self.elsewhere.hits.clear()
                        with self.assertRaises(drill.DrillError) as caught:
                            call(op, **kwargs)
                        self.assertEqual(
                            str(caught.exception),
                            "refusing: authenticated Discord request answered a redirect (not followed)")
                        self.assertEqual([(m, p) for m, p, _ in self.origin.hits],
                                         [(method, path)])
                        self.assertEqual(self.origin.hits[0][2], f"Bot {TOKEN}")
                        self.assertEqual(self.elsewhere.hits, [])

    def test_malformed_2xx_replies_become_drill_errors_and_restore_runs(self):
        cases = (
            ("notice-not-json", {("POST", MESSAGES_PATH): (200, {}, b"<html>REMOTE_BODY_SENTINEL")},
             "discord answered a non-JSON body on POST"),
            ("notice-not-object", {("POST", MESSAGES_PATH): (200, {}, b"[]")},
             "discord answered an unexpected body shape on POST"),
            ("notice-without-id", {("POST", MESSAGES_PATH): (200, {}, b"{}")},
             "discord notice reply carried no message id"),
            ("commands-not-json", {("GET", COMMANDS_PATH): (200, {}, b"\x80REMOTE_BODY_SENTINEL")},
             "discord answered a non-JSON body on GET"),
            ("commands-not-list", {("GET", COMMANDS_PATH): (200, {}, b'{"commands": []}')},
             "discord answered an unexpected body shape on GET"),
            ("slowmode-not-json", {("PATCH", CHANNEL_PATH): (200, {}, b"REMOTE_BODY_SENTINEL")},
             "discord answered a non-JSON body on PATCH"),
            ("slowmode-too-deep", {("PATCH", CHANNEL_PATH): (200, {}, b"[" * 65536)},
             "discord answered a non-JSON body on PATCH"),
        )
        call = drill.live_transport(TOKEN)
        for name, overrides, reason in cases:
            with self.subTest(case=name):
                self.origin.routes = discord_routes(overrides)
                self.origin.hits.clear()
                outcome = drill.run_drill(STAGING_GUILD, CHANNEL, REASON, call)
                self.assertEqual(outcome["result"], "fail")
                failed = [s for s in outcome["steps"] if s["result"] == "fail"]
                self.assertEqual(failed[0]["detail"], reason)
                names = [s["name"] for s in outcome["steps"]]
                for restore in ("restore-slowmode", "restore-unlock", "restore-notice-delete"):
                    self.assertIn(restore, names)
                blob = json.dumps(outcome)
                self.assertNotIn(TOKEN, blob)
                self.assertNotIn(REMOTE_SENTINEL, blob)

class _Loopback:
    """Isolated server that records the method, path and Authorization header."""

    def __init__(self, handler_for):
        self.hits = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def respond(self):
                outer.hits.append((self.command, self.path, self.headers.get("Authorization")))
                status, headers, body = handler_for(self.command, self.path)
                self.send_response(status)
                for key, value in headers.items():
                    self.send_header(key, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            do_GET = do_POST = do_PATCH = do_PUT = do_DELETE = respond

            def log_message(self, *args):
                pass

        self.server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.base = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()

class RedirectTransportTests(unittest.TestCase):
    """Real urllib opener and loopback transport; no Discord or Worker calls."""

    def setUp(self):
        env = mock.patch.dict(os.environ, {"NO_PROXY": "*", "no_proxy": "*",
                                       "HTTP_PROXY": "", "http_proxy": "",
                                       "ALL_PROXY": "", "all_proxy": ""})
        env.start()
        self.addCleanup(env.stop)

    def serve(self, handler_for):
        server = _Loopback(handler_for)
        self.addCleanup(server.close)
        return server

class DryRunBaselineTests(unittest.TestCase):
    """Builder pins: --dry-run runs the read-only baseline before planning."""

    MUTATING = ("post_notice", "patch_slowmode", "patch_overwrite",
                "delete_overwrite", "delete_notice")
    CHANNEL = "1234567890123456789"

    def setUp(self):
        guard = mock.patch("urllib.request.OpenerDirector.open",
                           side_effect=AssertionError("network in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.evidence = str(Path(tmp.name) / "evidence.json")

    def double_for(self, payload):
        calls = []

        def call(op, **kw):
            calls.append(op)
            if op == "get_channel":
                return dict(payload)
            raise AssertionError(f"unexpected dry-run op {op}")

        call.calls = calls
        return call

    def dry_run(self, payload):
        double = self.double_for(payload)
        argv = ["--guild-id", STAGING_GUILD, "--channel-id", self.CHANNEL,
               "--reason", REASON, "--dry-run", "--evidence", self.evidence]
        out = io.StringIO()
        with redirect_stdout(out):
            code = drill.main(argv, call=double)
        return code, out.getvalue(), double

    def open_channel(self):
        return {"id": self.CHANNEL, "guild_id": STAGING_GUILD,
                "rate_limit_per_user": 0, "permission_overwrites": []}

if __name__ == "__main__":
    unittest.main()
