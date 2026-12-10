"""Offline fixtures for scripts/container_stdout_read.py; loopback HTTP only, no Cloudflare."""

import copy
from datetime import datetime, timezone
import http.server
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import socket
import threading
import time
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import container_stdout_read as reader  # noqa: E402
import passive_gateway_evidence as gateway_evidence

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = Path(__file__).with_name("container_stdout_read.py")
FIXTURES = Path(__file__).with_name("fixtures")
REQUEST = json.loads((FIXTURES / "container_stdout_read_request.json").read_text())
RESPONSE = json.loads((FIXTURES / "container_stdout_read_response.json").read_text())
SERVICE = "11111111-2222-4333-8444-555555555555"
ACCOUNT = "0123456789abcdef0123456789abcdef"
END = "2026-10-11T12:20:00Z"
NOW = datetime(2026, 10, 11, 12, 30, 0, tzinfo=timezone.utc)
QUERY_ID = REQUEST["queryId"]
TOKEN = "tok-" + "A1b2C3d4" * 4  # fake; assembled so no scanner mistakes it for a credential

# Secret-like values are assembled at run time: the fixtures stay scanner-clean.
HOSTILE = {
    "url": "post" + "gresql://svc:hunter2@db.example.invalid/two_bot?sslmode=require",
    "bearer": "Bearer " + "q" * 24,
    "keyed": "api_key=" + "plain-secret-value",
    "discord": ".".join(["M" + "A" * 23, "abcdef", "z" * 27]),
    "opaque": "Zm9v" + "9" * 40,
    "snowflake": "9" * 18,
}

def fixture_response(**changes):
    packet = copy.deepcopy(RESPONSE)
    packet.update(changes)
    return packet

def hostile_event(message, **source):
    return {"dataset": "containers", "timestamp": 1791721190000,
            "source": {"message": message, **source},
            "$metadata": {"service": SERVICE, "level": "warn", "message": message}}

_FIXTURE = object()

class FakeTransport:
    """Records every call; answers the accounts list and the telemetry query."""

    def __init__(self, query_answer=_FIXTURE, accounts=None):
        self.calls = []
        self.query_answer = RESPONSE if query_answer is _FIXTURE else query_answer
        self.accounts = [{"id": ACCOUNT}] if accounts is None else accounts

    def __call__(self, method, path, body=None):
        self.calls.append((method, path, body))
        if path == "/accounts":
            return {"success": True, "result": self.accounts}
        return self.query_answer

def run_main(argv, transport=None, env=None):
    out, err = io.StringIO(), io.StringIO()
    code = reader.main(argv, env={} if env is None else env, transport=transport,
                       now=lambda: NOW, stdout=out, stderr=err)
    return code, out.getvalue(), err.getvalue()

def read_with(transport, **overrides):
    args = {"transport": transport, "service": SERVICE, "minutes": 5,
            "end": datetime(2026, 10, 11, 12, 20, tzinfo=timezone.utc), "limit": 100,
            "contains": None, "account_id": ACCOUNT, "query_id": QUERY_ID}
    args.update(overrides)
    return reader.read(args.pop("transport"), args.pop("service"), args.pop("minutes"),
                       args.pop("end"), args.pop("limit"), args.pop("contains"),
                       args.pop("account_id"), args.pop("query_id"))

class RequestShapeTests(unittest.TestCase):

    def test_zero_or_several_accounts_never_guess(self):
        for accounts in ([], [{"id": ACCOUNT}, {"id": "f" * 32}]):
            code, out, err = run_main(["--service", SERVICE, "--end", END],
                                      FakeTransport(accounts=accounts))
            self.assertEqual((code, out), (1, ""))
            self.assertEqual(err.strip(), "container_stdout_read: read failed (account_not_unique)")

class OutputTests(unittest.TestCase):

    def test_ansi_and_control_characters_never_reach_the_reader(self):
        legacy = read_with(FakeTransport())["events"][0]
        self.assertEqual(legacy["message"], "2026-10-11T12:18:20Z legacy text line before JSON logging")
        answer = copy.deepcopy(RESPONSE)
        answer["result"]["events"]["events"] = [hostile_event("a\x1b]0;title\x07b\x00c\nd\x9be")]
        message = read_with(FakeTransport(answer))["events"][0]["message"]
        self.assertFalse(re.search(r"[\x00-\x1f\x7f-\x9f]", message), repr(message))

class PassiveGatewayEvidenceTests(unittest.TestCase):
    SHA = "a1" * 20

    def event(self, msg, target, **fields):
        return hostile_event("[redacted]", msg=msg, target=target,
                             **{"build_sha": self.SHA, **fields})

    def packet(self, *events, **overrides):
        answer = fixture_response()
        answer["result"]["events"]["events"] = list(events)
        return read_with(FakeTransport(answer), **overrides)

    def summarize(self, packet):
        out = io.StringIO()
        argv = ["--service", SERVICE, "--sha", self.SHA,
                "--start", "2026-10-11T12:15:00Z", "--end", END]
        data = packet if isinstance(packet, bytes) else json.dumps(packet).encode()
        code = gateway_evidence.main(argv, stdin=io.BytesIO(data), stdout=out)
        return code, json.loads(out.getvalue())

    def test_same_build_stale_window_or_event_refuses_credit(self):
        ready = self.event("ready", "two_bot::gateway")
        packet = self.packet(ready)
        packet["window"]["start"] = "2026-10-11T12:14:00.000Z"
        self.assertEqual(self.summarize(packet), (1, {"verdict": "stale_evidence"}))
        packet = self.packet(ready)
        packet["events"][0]["ts"] = "2026-10-11T12:14:59.999Z"
        self.assertEqual(self.summarize(packet), (1, {"verdict": "stale_evidence"}))

class RedactionTests(unittest.TestCase):
    def packet_for(self, message, **source):
        answer = copy.deepcopy(RESPONSE)
        answer["result"]["events"]["events"] = [hostile_event(message, **source)]
        return read_with(FakeTransport(answer))

    def assert_hidden(self, packet, *secrets):
        text = json.dumps(packet)
        for secret in secrets:
            self.assertNotIn(secret, text)

    def test_every_secret_shape_is_replaced_in_the_message(self):
        message = " ".join(f"{label}:{HOSTILE[label]}" if label == "keyed" else HOSTILE[label]
                           for label in HOSTILE)
        packet = self.packet_for(message)
        self.assert_hidden(packet, "hunter2", "db.example.invalid", "q" * 24,
                           "plain-secret-value", "M" + "A" * 23, "z" * 27, "9" * 40, "9" * 18)
        self.assertGreaterEqual(packet["redactions"], 5)

    def test_structured_fields_are_redacted_too(self):
        packet = self.packet_for("x", error_class=HOSTILE["url"], step=HOSTILE["opaque"],
                                 cause="token=" + HOSTILE["opaque"], run_id=HOSTILE["opaque"])
        self.assert_hidden(packet, "hunter2", HOSTILE["opaque"])
        event = packet["events"][0]
        self.assertEqual(event["run_id"], "[redacted]")
        self.assertEqual(event["error_class"], "[redacted]")

class FenceTests(unittest.TestCase):
    def refuse(self, argv, env=None):
        transport = FakeTransport()
        code, out, err = run_main(argv, transport, env=env)
        self.assertEqual((code, out), (2, ""), argv)
        self.assertEqual(transport.calls, [], argv)
        self.assertEqual(err.count("\n"), 1, argv)
        return err

    def test_bad_arguments_refuse_before_anything_is_sent(self):
        base = ["--service", SERVICE, "--end", END]
        for argv in (
            ["--service", "not-a-uuid"],
            ["--service", "ABCDEF01-2222-4333-8444-555555555555"],
            [*base, "--minutes", "0"],
            [*base, "--minutes", str(reader.MAX_MINUTES + 1)],
            [*base, "--limit", "0"],
            [*base, "--limit", str(reader.MAX_LIMIT + 1)],
            [*base, "--contains", "bad\nline"],
            [*base, "--contains", "x" * (reader.MAX_CONTAINS + 1)],
            [*base, "--contains", ""],
            ["--service", SERVICE, "--end", "2026-10-11 12:20:00"],
            ["--service", SERVICE, "--end", "2026-13-40T99:00:00Z"],
            ["--service", SERVICE, "--end", "2026-10-11T12:30:01Z"],  # one second ahead of NOW
            [*base, "--account-id", "short"],
        ):
            with self.subTest(argv=argv):
                self.refuse(argv)

    def test_missing_or_malformed_token_refuses_without_a_transport(self):
        for env in ({}, {reader.TOKEN_ENV: ""}, {reader.TOKEN_ENV: "short"},
                    {reader.TOKEN_ENV: "has a space " * 3}, {reader.TOKEN_ENV: "a" * 201}):
            code, out, err = run_main(["--service", SERVICE, "--end", END], env=env)
            self.assertEqual((code, out), (2, ""), env)
            self.assertIn(reader.TOKEN_ENV, err)
            self.assertNotIn("short", err.replace("is not set to a read-only API token", ""))

class FailureTests(unittest.TestCase):
    def test_malformed_responses_fail_closed_with_a_fixed_line(self):
        events = RESPONSE["result"]["events"]["events"]
        broken = [
            [], None, "text", 5,
            {"success": False, "result": RESPONSE["result"]},
            {"success": True, "result": None},
            {"success": True, "result": {"events": {"events": "nope"}}},
            {"success": True, "result": {"events": {"events": ["x"]}}},
            {"success": True, "result": {"events": {"events": [{"timestamp": "late", "source": {}}]}}},
            {"success": True, "result": {"events": {"events": [{**events[0], "timestamp": 10 ** 30}]}}},
        ]
        for answer in broken:
            with self.subTest(answer=str(answer)[:60]):
                code, out, err = run_main(["--service", SERVICE, "--end", END], FakeTransport(answer),
                                          env={reader.ACCOUNT_ENV: ACCOUNT})
                self.assertEqual((code, out), (1, ""))
                self.assertEqual(err.strip(), "container_stdout_read: read failed (bad_response)")

class _Recorder(http.server.BaseHTTPRequestHandler):
    """Loopback stand-in for api.cloudflare.com; behaviour is set on the server."""

    def log_message(self, *args):
        pass

    def _handle(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        self.server.seen.append((self.command, self.path, dict(self.headers), body))
        status, payload, extra = self.server.reply(self)
        raw = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        self.send_response(status)
        for name, value in extra.items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    do_GET = do_POST = do_PUT = do_DELETE = do_PATCH = _handle

class LoopbackTests(unittest.TestCase):
    def setUp(self):
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Recorder)
        self.server.seen = []
        self.server.reply = lambda handler: (200, RESPONSE, {})
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.transport = reader.HttpTransport(TOKEN, base=self.base, timeout=5)
        self.query_path = f"/accounts/{ACCOUNT}/workers/observability/telemetry/query"

    def test_nothing_but_the_two_reads_can_be_sent(self):
        for method, path, body in (
            ("PUT", self.query_path, REQUEST),
            ("DELETE", self.query_path, None),
            ("PATCH", "/accounts", {}),
            ("POST", "/accounts", {}),
            ("GET", "/user/tokens/verify", None),
            ("GET", f"/accounts/{ACCOUNT}/workers/scripts", None),
            ("POST", f"/accounts/{ACCOUNT}/workers/observability/telemetry/query/../keys", REQUEST),
            ("POST", "/accounts/short/workers/observability/telemetry/query", REQUEST),
            ("GET", "/accounts", {"x": 1}),
        ):
            with self.subTest(method=method, path=path):
                with self.assertRaises(reader.Refused):
                    self.transport(method, path, body)
        self.assertEqual(self.server.seen, [])

    def test_http_errors_become_fixed_classes_and_never_echo_the_body(self):
        leak = "LEAK-" + HOSTILE["opaque"]
        for status, name in ((401, "unauthorized"), (403, "unauthorized"), (429, "rate_limited"),
                             (400, "bad_request"), (404, "bad_request"), (502, "server_error")):
            self.server.reply = lambda handler, status=status: (status, {"error": leak, "token": TOKEN}, {})
            code, out, err = run_main(["--service", SERVICE, "--end", END], self.transport,
                                      env={reader.ACCOUNT_ENV: ACCOUNT})
            self.assertEqual((code, out), (1, ""), status)
            self.assertEqual(err.strip(), f"container_stdout_read: read failed ({name})")
            self.assertNotIn(leak, err)
            self.assertNotIn(TOKEN, err)

    def test_redirect_is_not_followed_and_the_token_goes_nowhere_else(self):
        other = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Recorder)
        other.seen = []
        other.reply = lambda handler: (200, RESPONSE, {})
        threading.Thread(target=other.serve_forever, daemon=True).start()
        self.addCleanup(other.server_close)
        self.addCleanup(other.shutdown)
        target = f"http://127.0.0.1:{other.server_address[1]}/elsewhere"
        self.server.reply = lambda handler: (302, b"", {"Location": target})
        with self.assertRaises(reader.ReadFailed):
            self.transport("POST", self.query_path, REQUEST)
        self.assertEqual(other.seen, [])


if __name__ == "__main__":
    unittest.main()
