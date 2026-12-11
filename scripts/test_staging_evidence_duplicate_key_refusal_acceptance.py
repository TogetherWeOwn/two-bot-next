#!/usr/bin/env python3

import io
import json
import socket
import struct
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_probe as probe
import staging_voice_smoke as smoke
import staging_voice_synthetic as synth

SMOKE_GET_JSON_DUP = "interactions endpoint answered 200 with duplicate JSON object keys"
SMOKE_HEALTH_DUP = "GET /health carries duplicate JSON object keys"
SMOKE_READYZ_DUP = "GET /readyz carries duplicate JSON object keys"
PROBE_HEALTH_DUP = "GET /health: carries duplicate JSON object keys"
PROBE_READYZ_DUP = "GET /readyz: carries duplicate JSON object keys"
SYNTH_REST_DUP = "Discord REST read carries duplicate JSON object keys"
SYNTH_FRAME_DUP = "gateway frame carries duplicate JSON object keys"

DUP_TOKEN = "duplicate JSON object keys"

HOSTILE_KEY = "SENTINEL_dupkey_F3_hostile_9f31"
HOSTILE_VALUE = "SENTINEL_dupkey_F3_value_7c42"

STAGING_APP = smoke.STAGING_APPLICATION_ID
OTHER_APP = "1111111111111111111"
STAGING_GUILD = "1545644954272137297"
TOKEN = "RAW_SECRET_SENTINEL_never_disclose_bot_token"
ROOM = "1546211378430345286"

READY_COMPONENTS = '[["process", "ready"], ["gateway", "ready"]]'
DOWN_COMPONENTS = '[["process", "ready"], ["gateway", "down"]]'

def smoke_fetch(routes, requested):
    def fake(url):
        requested.append(url)
        if url not in routes:
            raise AssertionError(f"unexpected offline fixture route: {url}")
        response = routes[url]
        if isinstance(response, Exception):
            raise response
        return response
    return fake

def smoke_body(value):
    if isinstance(value, bytes):
        return 200, value
    return 200, json.dumps(value).encode()

class SmokeIdentityDuplicateTests(unittest.TestCase):

    def setUp(self):
        guard = mock.patch.object(smoke.urllib.request.OpenerDirector, "open",
                                  side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)

    def identity_url(self):
        return f"{smoke.API}/users/@me"

    def assert_get_json_refuses(self, raw):
        fetch = smoke_fetch({self.identity_url(): (200, raw)}, [])
        with self.assertRaises(smoke.SmokeError) as caught:
            smoke.get_json(fetch, self.identity_url())
        self.assertEqual(str(caught.exception), SMOKE_GET_JSON_DUP)
        self.assertIn(DUP_TOKEN, str(caught.exception))

    def test_id_conflicting_orders_refused(self):
        good = f'{{"id": "{STAGING_APP}"}}'
        bad = f'{{"id": "{OTHER_APP}"}}'
        self.assert_get_json_refuses(
            ('{"id": "%s", "username": "x", "id": "%s"}' % (OTHER_APP, STAGING_APP)).encode())
        self.assert_get_json_refuses(
            ('{"id": "%s", "username": "x", "id": "%s"}' % (STAGING_APP, OTHER_APP)).encode())
        self.assertNotEqual(good, bad)

    def test_valid_identity_still_authenticates(self):
        fetch = smoke_fetch({self.identity_url(): smoke_body(
            {"id": STAGING_APP, "username": "fixture"})}, [])
        self.assertEqual(smoke.check_identity(fetch), STAGING_APP)

class SmokeRegistrationDuplicateTests(unittest.TestCase):

    def setUp(self):
        guard = mock.patch.object(smoke.urllib.request.OpenerDirector, "open",
                                  side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)

class SmokeWorkerDuplicateTests(unittest.TestCase):

    def check(self, health_body, readyz_body=None):
        def fake_fetch_worker(url):
            if url.endswith("/health"):
                return 200, health_body
            if url.endswith("/readyz"):
                return 200, readyz_body if readyz_body is not None else b"{}"
            raise AssertionError(f"unexpected Worker GET {url}")

        with mock.patch.object(smoke, "fetch_worker", side_effect=fake_fetch_worker):
            return smoke.check_worker("https://two-bot-next-staging.5150.workers.dev")

class SmokeMainDuplicateTests(unittest.TestCase):

    def setUp(self):
        guard = mock.patch.object(smoke.urllib.request.OpenerDirector, "open",
                                  side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.evidence = str(Path(tmp.name) / "evidence.json")

class ProbeDuplicateTests(unittest.TestCase):

    def reply(self, body, status=200):
        return probe.Reply(status, {}, body)

    def run_with(self, health=None, readyz=None):
        def fetch(method, path):
            if path == "/health" and health is not None:
                return self.reply(health)
            if path == "/readyz" and readyz is not None:
                return self.reply(readyz)
            if path == "/health":
                return self.reply('{"status": "ok"}')
            if path == "/readyz":
                return self.reply('{"components": %s}' % READY_COMPONENTS)
            if path == "/healthz":
                return self.reply("ok\n") if method == "GET" else self.reply("")
            return probe.Reply(404, {}, "not found\n")

        return {r["name"]: r for r in probe.run_probes(fetch, unknown_slug="probe-0123456789ab")}

class SyntheticRestDuplicateTests(unittest.TestCase):

    def response(self, payload, seen, status=200):
        class _Resp:
            def read(self, n):
                seen.append(n)
                return payload

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        resp = _Resp()
        resp.status = status
        return resp

    def assert_rest_refuses(self, raw):
        seen = []
        with mock.patch.object(synth, "_open_no_redirect",
                               return_value=self.response(raw, seen)):
            with self.assertRaises(ValueError) as caught:
                synth.rest("t", f"/channels/{ROOM}")
        self.assertEqual(str(caught.exception), SYNTH_REST_DUP)
        self.assertIn(DUP_TOKEN, str(caught.exception))
        self.assertEqual(seen, [synth.MAX_BODY_BYTES + 1])

    def assert_patch_refuses(self, raw):
        seen = []
        with mock.patch.object(synth, "_open_no_redirect",
                               return_value=self.response(raw, seen)):
            with self.assertRaises(ValueError) as caught:
                synth.rest_patch("t", f"/channels/{ROOM}", {"name": "x"})
        self.assertEqual(str(caught.exception), SYNTH_REST_DUP)
        self.assertEqual(seen, [synth.MAX_BODY_BYTES + 1])

class SyntheticFrameDuplicateTests(unittest.TestCase):

    def frame(self, opcode, payload, fin=True):
        head = bytes([(0x80 if fin else 0) | opcode])
        n = len(payload)
        if n < 126:
            head += bytes([n])
        elif n < 65536:
            head += bytes([126]) + struct.pack(">H", n)
        else:
            head += bytes([127]) + struct.pack(">Q", n)
        return head + payload

    def recv_once(self, payload):
        ours, theirs = socket.socketpair()
        self.addCleanup(ours.close)
        self.addCleanup(theirs.close)
        ws = synth.WebSocket.__new__(synth.WebSocket)
        ws.sock, ws.lock = ours, threading.Lock()
        theirs.sendall(self.frame(0x1, payload))
        return ws.recv()

    def assert_frame_refuses(self, payload):
        with self.assertRaises(ValueError) as caught:
            self.recv_once(payload)
        self.assertEqual(str(caught.exception), SYNTH_FRAME_DUP)
        self.assertIn(DUP_TOKEN, str(caught.exception))

    def test_op_conflicting_orders_refused(self):
        self.assert_frame_refuses(b'{"op": 0, "t": "X", "op": 10}')
        self.assert_frame_refuses(b'{"op": 10, "t": "X", "op": 0}')

    def test_valid_frame_still_reassembles(self):
        got = self.recv_once(b'{"op": 10, "d": {"heartbeat_interval": 41250}}')
        self.assertEqual(got["op"], 10)
        self.assertEqual(got["d"]["heartbeat_interval"], 41250)

if __name__ == "__main__":
    unittest.main()
