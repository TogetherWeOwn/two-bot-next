"""Offline tests for scripts/staging_web_jobs_qualify.py."""

import datetime
import hashlib
import hmac
import http.client
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import staging_web_jobs_qualify as qualify

SECRET = "ab" * 32
NOW = datetime.datetime(2026, 12, 3, 18, 30, tzinfo=datetime.timezone.utc)


class FakeReceiver:

    def __init__(self, upsert_status=200, receipt=None, cancel_enabled=True):
        self.mapped, self.cancel_enabled = set(), cancel_enabled
        self.receipt = {"outcome": "created", "event_id": "123456789012345678"} if receipt is None else receipt
        self.seen = set()
        self.calls = []
        self.upsert_status = upsert_status

    def __call__(self, secret, body, timestamp, nonce, key):
        self.calls.append((secret, body, timestamp, nonce, key))
        expected = "sha256=" + hmac.new(SECRET.encode(), qualify.canonical(timestamp, nonce, body).encode(),
                                        hashlib.sha256).hexdigest()
        if qualify.sign(secret, timestamp, nonce, body) != expected:
            return 401, {"ok": False, "request_id": "r1", "error": {"code": "unauthorized"}}
        if nonce in self.seen:
            return 409, {"ok": False, "request_id": "r4", "error": {"code": "replayed"}}
        self.seen.add(nonce)
        payload = json.loads(body)
        if payload["action"] == "event.cancel":
            if payload["event_key"] not in self.mapped or not self.cancel_enabled:
                return 403, {"ok": False, "request_id": "r2", "error": {"code": "action_not_allowed"}}
            return 200, {"ok": True, "result": {"outcome": "cancelled", "event_id": "123456789012345678"}}
        if self.upsert_status != 200:
            return self.upsert_status, {"ok": False, "request_id": "r3", "error": {"code": "unavailable"}}
        self.mapped.add(payload["event_key"])
        return 200, {"ok": True, "request_id": "r3", "result": self.receipt}


class SigningTest(unittest.TestCase):
    def test_canonical_string_matches_the_receiver_contract(self):
        body = b'{"a":1}'
        self.assertEqual(qualify.canonical("1700000000", "0" * 32, body),
                         "POST\n/internal/actions\n1700000000\n" + "0" * 32 + "\n"
                         + hashlib.sha256(body).hexdigest())

    def test_upsert_is_run_scoped_and_in_the_future(self):
        body = json.loads(qualify.upsert_body("123", NOW))
        self.assertEqual(body["action"], "event.upsert")
        self.assertEqual(body["event_key"], "web-jobs-qualify-123")
        self.assertLessEqual(len(body["event_key"]), 64)
        self.assertEqual(body["starts_at"], "2026-12-10T18:00:00Z")
        self.assertEqual(body["ends_at"], "2026-12-10T19:00:00Z")


class QualifyTest(unittest.TestCase):
    def test_all_four_checks_pass_against_a_conforming_receiver(self):
        receiver = FakeReceiver()
        report = qualify.qualify(SECRET, "123", send=receiver, now=NOW, clock=lambda: 1700000000)
        self.assertTrue(report["passed"], report)
        self.assertEqual([c["check"] for c in report["checks"]],
                         ["wrong_secret", "unmapped_cancel", "upsert", "replay", "cancel"])
        self.assertEqual(receiver.calls[2][1:], receiver.calls[3][1:], "replay resends identical bytes")

    def test_failed_upsert_fails_the_run(self):
        report = qualify.qualify(SECRET, "123", send=FakeReceiver(upsert_status=503), now=NOW)
        self.assertFalse(report["passed"])
        self.assertEqual([c["passed"] for c in report["checks"]], [True, True, False, True, False])

    def test_a_cut_off_or_timed_out_read_is_a_failed_probe_not_a_crash(self):
        for error in (http.client.IncompleteRead(b"{"), TimeoutError(), http.client.RemoteDisconnected()):
            with self.subTest(error=error), patch.object(qualify._OPENER, "open", side_effect=error):
                self.assertEqual(qualify.post(SECRET, b"{}", "1", "0" * 32, "key-12345"), (None, None))

    def test_upsert_without_an_event_receipt_fails(self):
        for receipt in ({}, {"outcome": "created"}, {"outcome": "noop", "event_id": "123456789012345678"},
                        {"outcome": "created", "event_id": "1"}):
            with self.subTest(receipt=receipt):
                report = qualify.qualify(SECRET, "123", send=FakeReceiver(receipt=receipt), now=NOW)
                self.assertFalse(report["checks"][2]["passed"])

    def test_disabled_web_jobs_cancel_fails_the_run(self):
        report = qualify.qualify(SECRET, "123", send=FakeReceiver(cancel_enabled=False), now=NOW)
        self.assertEqual([c["passed"] for c in report["checks"]], [True, True, True, True, False])

    def test_a_lost_upsert_answer_still_sends_the_cleanup_cancel(self):
        receiver = FakeReceiver()
        def lost(*args):
            answer = receiver(*args)
            return (None, None) if json.loads(args[1])["action"] == "event.upsert" else answer
        report = qualify.qualify(SECRET, "123", send=lost, now=NOW)
        self.assertEqual([c["passed"] for c in report["checks"]], [True, True, False, False, True])

    def test_upsert_key_is_stable_across_reruns_of_the_same_run(self):
        first, second = FakeReceiver(), FakeReceiver()
        qualify.qualify(SECRET, "123", send=first, now=NOW)
        qualify.qualify(SECRET, "123", send=second, now=NOW)
        self.assertEqual(first.calls[2][4], "web-jobs-qualify-123-upsert")
        self.assertEqual(first.calls[2][4], second.calls[2][4])

    def test_the_secret_never_enters_the_report(self):
        report = qualify.qualify(SECRET, "123", send=FakeReceiver(), now=NOW)
        self.assertNotIn(SECRET, json.dumps(report))


class ConfigTest(unittest.TestCase):
    def test_rejects_malformed_secret_and_run_id(self):
        for env in ({"TWO_WEB_JOBS_SECRET": "AB" * 32, "RUN_ID": "1"},
                    {"TWO_WEB_JOBS_SECRET": "ab" * 31, "RUN_ID": "1"},
                    {"TWO_WEB_JOBS_SECRET": SECRET, "RUN_ID": "0"},
                    {"RUN_ID": "1"}):
            with self.subTest(env=env), self.assertRaises(qualify.QualifyError):
                qualify.configured(env)


if __name__ == "__main__":
    unittest.main()
