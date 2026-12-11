import contextlib
import io
import json
import os
import struct
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_voice_synthetic as synth

FRAME_MSG = "gateway frame answered over the byte cap"
MESSAGE_MSG = "gateway message answered over the byte cap"
HELLO_MSG = "gateway hello was malformed"
DISPATCH_MSG = "gateway dispatch was malformed"

SENTINEL = "SENTINEL_WIRE_BYTES_must_not_echo"
FAKE_TOKEN = "TOK"

def frame(opcode, payload, fin=True):
    head = bytes([(0x80 if fin else 0) | opcode])
    n = len(payload)
    if n < 126:
        head += bytes([n])
    elif n < 65536:
        head += bytes([126]) + struct.pack(">H", n)
    else:
        head += bytes([127]) + struct.pack(">Q", n)
    return head + payload

def padded_json(obj, size):
    raw = json.dumps(obj).encode()
    assert len(raw) <= size, "fixture must fit the target size"
    return raw + b" " * (size - len(raw))

class FakeSocket:
    def __init__(self, data):
        self._buf = bytearray(data)
        self.requested = []
        self.timeouts = []
        self.sent = []
        self.closed = False

    def recv(self, n):
        self.requested.append(n)
        chunk = bytes(self._buf[:n])
        del self._buf[:n]
        return chunk

    def settimeout(self, timeout):
        self.timeouts.append(timeout)

    def sendall(self, data):
        self.sent.append(bytes(data))

    def close(self):
        self.closed = True

class FakeGateway:
    def __init__(self, script):
        self._script = list(script)
        self.sent = []
        self.sock = FakeSocket(b"")
        self.closed = False

    def recv(self):
        assert self._script, "test bug: gateway script exhausted"
        return self._script.pop(0)

    def send(self, payload):
        self.sent.append(payload)

    def close(self):
        self.closed = True

def reader(data):
    ws = synth.WebSocket.__new__(synth.WebSocket)
    sock = FakeSocket(data)
    ws.sock, ws.lock = sock, threading.Lock()
    return ws, sock

def pump_session(script):
    session = synth.Session.__new__(synth.Session)
    session.ws = FakeGateway(script)
    session.seq, session.events, session.me = None, [], None
    return session

class GatewayCapTest(unittest.TestCase):
    CAP = synth.MAX_BODY_BYTES

    def test_huge_declared_length_refuses_before_an_unbounded_read(self):
        header = b"\x81\x7f" + struct.pack(">Q", 2**40)
        ws, sock = reader(header + b"0123456789abcdef")
        try:
            ws.recv()
        except Exception as exc:
            self.assertLessEqual(sum(sock.requested), 1024,
                                 "the declared length must be validated before the payload is read")
            self.assertEqual(str(exc), FRAME_MSG)
            self.assertNotIn(SENTINEL, str(exc))
        else:
            self.fail("a frame declaring 2**40 bytes was read instead of refused")

class GatewayHelloTest(unittest.TestCase):
    def hello_fails(self, hello):
        gateway = FakeGateway([hello])
        with mock.patch.object(synth, "WebSocket", return_value=gateway):
            try:
                synth.Session(FAKE_TOKEN)
            except Exception as exc:
                self.assertEqual(str(exc), HELLO_MSG)
                self.assertNotIn(SENTINEL, str(exc))
            else:
                self.fail(f"malformed hello was accepted: {hello!r}")

    def test_hello_missing_or_non_numeric_interval_refuses(self):
        for bad in ({}, {"heartbeat_interval": None},
                    {"heartbeat_interval": "41250"},
                    {"heartbeat_interval": [41250]}):
            with self.subTest(d=bad):
                self.hello_fails({"op": 10, "d": bad, "note": SENTINEL})

class GatewayDispatchTest(unittest.TestCase):
    def dispatch_fails(self, message):
        session = pump_session([message])
        try:
            session.pump(lambda event: False, time.monotonic() + 5)
        except Exception as exc:
            self.assertEqual(str(exc), DISPATCH_MSG)
            self.assertNotIn(SENTINEL, str(exc))
        else:
            self.fail(f"malformed dispatch was accepted: {message!r}")

    def test_dispatch_missing_t_or_d_refuses(self):
        for bad in ({"op": 0, "s": 5, "note": SENTINEL},
                    {"op": 0, "s": 5, "t": "READY", "note": SENTINEL},
                    {"op": 0, "s": 5, "d": {}, "note": SENTINEL}):
            with self.subTest(message=bad):
                self.dispatch_fails(bad)

class GatewayRunVerdictTest(unittest.TestCase):
    def run_with_script(self, script):
        gateway = FakeGateway(script)
        with tempfile.TemporaryDirectory() as tmp:
            out = str(Path(tmp) / "out.json")
            with mock.patch.object(synth, "WebSocket", return_value=gateway), \
                    mock.patch.object(synth, "rest",
                                      side_effect=AssertionError("must not reach REST")), \
                    mock.patch.object(synth, "rest_patch",
                                      side_effect=AssertionError("must not reach REST")), \
                    mock.patch.dict(os.environ,
                                    {"TWO_VOICE_SYNTHETIC_BOT_TOKEN": FAKE_TOKEN},
                                    clear=False):
                os.environ.pop("TWO_STAGING_METRICS_TOKEN", None)
                os.environ.pop("STAGING_WORKER_URL", None)
                stdout, stderr = io.StringIO(), io.StringIO()
                with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                    code = synth.main(["--evidence", out])
            evidence = json.loads(Path(out).read_text())
        return code, stdout.getvalue(), stderr.getvalue(), evidence

    def assert_run_fail(self, result, message):
        code, stdout, stderr, evidence = result
        self.assertEqual(code, 1)
        self.assertEqual(len(evidence["checks"]), 1)
        failed = evidence["checks"][0]
        self.assertEqual((failed["check"], failed["verdict"]), ("run", "FAIL"))
        self.assertIn(message, failed["detail"])
        self.assertIn(message, stdout)
        self.assertNotIn(SENTINEL, failed["detail"])
        self.assertNotIn(SENTINEL, stdout)
        self.assertNotIn("Traceback", stderr)

if __name__ == "__main__":
    unittest.main()
