"""Offline fixtures for the container gate; no Docker or Cargo needed."""

import contextlib
import importlib.util
import io
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("container_smoke", Path(__file__).with_name("container-smoke.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)

def tar_of(path, data, mode=0o644, extra=()):
    """The archive `docker cp CONTAINER:PATH -` writes for one file."""
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w") as tar:
        for name, content, member_mode in ((Path(path).name, data, mode), *extra):
            info = tarfile.TarInfo(name)
            info.size, info.mode = len(content), member_mode
            tar.addfile(info, io.BytesIO(content))
    return buffer.getvalue()

class DockerFixture:
    def __init__(self):
        self.calls = []
        self.image_size = 110 * smoke.MIB
        self.daemon_size = 140 * smoke.MIB
        self.image_id = "sha256:" + "a" * 64
        self.history_output = None
        self.history_error = None
        self.binary_size = 7 * smoke.MIB
        self.user = "65532:65532"
        self.health_command = ["CMD", smoke.BINARY, "--healthcheck"]
        self.ca_bundle = "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n"
        self.bundle_mode = 0o644
        self.archives = {}
        self.pid = 4242
        self.uids = ["65532"] * 4
        self.top_header = "PID   RUID   EUID   SUID   FSUID"
        self.live_health_exit = 0
        self.dead_health_exit = 1
        self.health_status = "healthy"
        self.exit_code = "0"
        self.oom = False
        self.port = "127.0.0.1:32768\n"
        self.wait_timeout = False
        self.probe_timeout = False
        self.measure_timeout = False
        self.stopped = False

    def __call__(self, *args, **kwargs):
        self.calls.append((args, kwargs))
        output = ""
        code = 0
        if args[:2] == ("image", "inspect"):
            output = json.dumps([{"Id": self.image_id, "Size": self.daemon_size, "Config": {
                "User": self.user, "Healthcheck": {"Test": self.health_command},
            }}])
        elif args[0] == "history":
            if self.history_error is not None:
                raise self.history_error
            # Two layers summing to image_size (inspect .Size is not used).
            output = self.history_output if self.history_output is not None else f"{self.image_size - 4096}\n4096\n0\n"
        elif args[0] == "create":
            output = "f" * 64 + "\n"
        elif args[0] == "cp":
            if self.measure_timeout:
                raise subprocess.TimeoutExpired(["docker", *args], kwargs.get("timeout"))
            path = args[2].partition(":")[2]
            if path in self.archives:
                output = self.archives[path]
            elif path == smoke.BINARY:
                output = tar_of(path, bytes(self.binary_size), 0o755)
            else:
                output = tar_of(path, self.ca_bundle.encode(), self.bundle_mode)
        elif args[0] == "port":
            output = self.port
        elif args[0] == "inspect":
            output = json.dumps([{"State": {
                "Running": not self.stopped, "OOMKilled": self.oom, "Pid": self.pid,
                "Health": {"Status": self.health_status},
            }}])
        elif args[0] == "top":
            # A sibling process first: PID 1 is selected by host PID, not order.
            output = f"{self.top_header}\n4300   0   0   0   0\n4242   " + "   ".join(self.uids) + "\n"
        elif args[0] == "exec":
            code = self.live_health_exit
        elif args[0] == "run" and "--healthcheck" in args:
            if self.probe_timeout:
                raise subprocess.TimeoutExpired(["docker", *args], kwargs.get("timeout"))
            code = self.dead_health_exit
        elif args[0] == "wait":
            if self.wait_timeout:
                raise subprocess.TimeoutExpired("docker wait", kwargs["timeout"])
            self.stopped = True
            output = self.exit_code
        return subprocess.CompletedProcess(args, code, output, "")

    def removals(self):
        return [args for args, _ in self.calls if args[:2] == ("rm", "--force")]

def serve_in_thread(handler_class):
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler_class)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server

def server_url(server, path):
    return f"http://127.0.0.1:{server.server_address[1]}{path}"

def json_reply(handler, status, body):
    handler.send_response(status)
    handler.send_header("Content-Type", "application/json")
    handler.send_header("Content-Length", str(len(body)))
    handler.end_headers()
    handler.wfile.write(body)

class FlakyHealthHandler(BaseHTTPRequestHandler):
    """Closes the first /health connection unanswered (RemoteDisconnected)."""

    unanswered = True

    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path == "/health" and type(self).unanswered:
            type(self).unanswered = False
            self.connection.close()
            return
        json_reply(self, 200, b'{"status": "ok"}')

class TruncatedBodyHandler(BaseHTTPRequestHandler):
    """Promises 16 body bytes, sends 8, then closes (dropped mid-body)."""

    truncate = True

    def log_message(self, *args):
        pass

    def do_GET(self):
        if type(self).truncate:
            type(self).truncate = False
            self.send_response(200)
            self.send_header("Content-Length", "16")
            self.end_headers()
            self.wfile.write(b'{"statu')
            self.connection.close()
            return
        json_reply(self, 200, b'{"status": "ok"}')

class RedirectReadyzHandler(BaseHTTPRequestHandler):
    """/readyz 302 -> /other 503 with the expected JSON (the review repro)."""

    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path == "/readyz":
            self.send_response(302)
            self.send_header("Location", "/other")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if self.path == "/other":
            json_reply(self, 503, b'{"components": [["process", "ready"], ["gateway", "down"], ["database", "down"]]}')
        else:
            json_reply(self, 200, b'{"status": "ok"}')

def padded_json(size):
    """A valid JSON object of exactly `size` bytes (trailing whitespace)."""
    head = b'{"status": "ok"}'
    return head + b" " * (size - len(head))

class SizedBodyHandler(BaseHTTPRequestHandler):
    """Answers every GET with a valid JSON body of `size` bytes."""

    size = 0
    user_agents = []

    def log_message(self, *args):
        pass

    def do_GET(self):
        type(self).user_agents.append(self.headers.get("User-Agent"))
        try:
            json_reply(self, 200, padded_json(type(self).size))
        except OSError:
            pass  # the client refused the body and hung up mid-write

class EndlessBodyHandler(BaseHTTPRequestHandler):
    """Streams a close-delimited body with no Content-Length, until hung up on."""

    written = 0
    ended = threading.Event()

    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Connection", "close")
        self.end_headers()
        chunk = b" " * 4096
        try:
            # Far more than any socket buffer: an unbounded client would take
            # all of it, a bounded one leaves this blocked then broken-piped.
            while type(self).written < 256 * smoke.MIB:
                self.wfile.write(chunk)
                self.wfile.flush()
                type(self).written += len(chunk)
        except OSError:
            pass
        finally:
            type(self).ended.set()

class HttpHelperTests(unittest.TestCase):
    def tearDown(self):
        FlakyHealthHandler.unanswered = True
        TruncatedBodyHandler.truncate = True
        SizedBodyHandler.user_agents = []
        EndlessBodyHandler.written = 0
        EndlessBodyHandler.ended.clear()

    def sized_get(self, size):
        SizedBodyHandler.size = size
        server = serve_in_thread(SizedBodyHandler)
        try:
            return smoke.http_response(server_url(server, "/readyz"))
        finally:
            server.shutdown()
            server.server_close()

    def test_endless_body_is_cut_off_near_the_cap(self):
        server = serve_in_thread(EndlessBodyHandler)
        try:
            with self.assertRaises(smoke.BodyTooLarge):
                smoke.http_response(server_url(server, "/health"))
            self.assertTrue(EndlessBodyHandler.ended.wait(10), "client never hung up")
            # Loopback socket buffers hold a few MiB at most; reading the
            # whole 256 MiB stream would have written all of it.
            self.assertLess(EndlessBodyHandler.written, 64 * smoke.MIB)
        finally:
            server.shutdown()
            server.server_close()

    def test_early_close_is_a_retryable_miss_not_a_crash(self):
        server = serve_in_thread(FlakyHealthHandler)
        try:
            url = server_url(server, "/health")
            self.assertEqual(smoke.http_response(url), (None, None))
            self.assertEqual(smoke.http_response(url), (200, {"status": "ok"}))
        finally:
            server.shutdown()
            server.server_close()

    def test_redirect_is_returned_not_followed(self):
        server = serve_in_thread(RedirectReadyzHandler)
        try:
            code, body = smoke.http_response(server_url(server, "/readyz"))
            self.assertEqual(code, 302)
            self.assertIsNone(body)
        finally:
            server.shutdown()
            server.server_close()

PARKED_JOB = {"parked": True, "running": False, "last_start": None,
              "last_success": None, "last_error_class": None,
              "consecutive_failures": 0}

def parked_readyz_body():
    return {"components": [["process", "ready"], ["gateway", "down"], ["database", "down"], ["token_invalid", "ready"]],
            "jobs": {name: dict(PARKED_JOB) for name in (
                "counter", "rank", "scheduled_events", "settings", "presence_probe",
                "community_scorecard", "inactivity", "audit_retry",
                "self_role_recovery", "scheduled_messages", "feeds",
                "member_unban_sweep", "retention", "lfg_sweep", "giveaway_countdown",
                "giveaway_draw", "voice_heat",
            )}}

class ContainerSmokeTests(unittest.TestCase):
    def setUp(self):
        self.fixture = DockerFixture()
        self.clock = 0
        self.http = lambda url: (503, parked_readyz_body()) if url.endswith("/readyz") else (200, {"status": "ok"})

    def tick(self):
        self.clock += 1
        return self.clock

    def run_smoke(self, live_http=False, image="two-bot:fixture", **kwargs):
        if live_http:
            http_patcher = contextlib.nullcontext()
        else:
            http_patcher = patch.object(
                smoke, "http_response", side_effect=lambda url: self.http(url))
        with patch.object(smoke, "docker", self.fixture), \
                http_patcher, \
                patch.object(smoke.time, "monotonic", side_effect=self.tick), \
                patch.object(smoke.time, "sleep"), \
                patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": ""}), \
                contextlib.redirect_stdout(io.StringIO()) as output:
            smoke.smoke(image, **kwargs)
        return output.getvalue()

    def assert_rejected(self, message, **kwargs):
        with self.assertRaisesRegex(RuntimeError, message):
            self.run_smoke(**kwargs)

    def assert_history_rejected(self, history, message):
        self.fixture = DockerFixture()
        self.fixture.history_output = history
        self.fixture.daemon_size = 1  # A valid, tiny Size cannot rescue history.
        self.assert_rejected(message)
        self.assertEqual([args[0] for args, _ in self.fixture.calls], ["image", "history"])

    def assert_history_subprocess_failure(self, error):
        self.fixture.history_error = error
        self.fixture.daemon_size = 1
        # Exercise the real docker wrapper, not just the smoke's Docker mock.
        with patch.object(smoke.subprocess, "run", side_effect=lambda command, **kwargs: self.fixture(*command[1:], **kwargs)), \
                patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": ""}), \
                contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(type(error)) as raised:
                smoke.smoke("two-bot:fixture")
        self.assertIs(raised.exception, error)
        self.assertEqual([args[0] for args, _ in self.fixture.calls], ["image", "history"])
        args, kwargs = self.fixture.calls[-1]
        self.assertEqual(args[-1], self.fixture.image_id)
        self.assertEqual(kwargs, {"capture_output": True, "text": True, "timeout": 30, "check": True})

    def test_root_pid_fails_even_with_non_root_image_metadata(self):
        for index in range(4):
            with self.subTest(uid_field=index):
                self.fixture = DockerFixture()
                self.fixture.uids[index] = "0"
                self.assert_rejected("PID 1 is root")
                self.assertEqual(self.fixture.calls[-1][0][:2], ("rm", "--force"))
        top = next(args for args, _ in self.fixture.calls if args[0] == "top")
        self.assertEqual(top[2:], ("-o", "pid,ruid,euid,suid,fsuid"))

class MalformedInspectRegressionTests(unittest.TestCase):
    """Review regression: malformed `image inspect` FAILs clean, never tracebacks."""

    def run_cli(self, stdout):
        calls = []

        def docker(*args, **kwargs):
            calls.append(args)
            if args[:2] == ("image", "inspect"):
                return subprocess.CompletedProcess(args, 0, stdout, "")
            raise AssertionError(f"unexpected docker call: {args!r}")

        with patch.object(smoke, "docker", docker), \
                patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": ""}), \
                patch.object(sys, "argv", ["container-smoke.py", "two-bot:fixture"]), \
                contextlib.redirect_stdout(io.StringIO()) as out, \
                contextlib.redirect_stderr(io.StringIO()) as err, \
                self.assertRaises(SystemExit) as caught:
            smoke.main()
        return caught.exception, out.getvalue(), err.getvalue(), calls

if __name__ == "__main__":
    unittest.main()
