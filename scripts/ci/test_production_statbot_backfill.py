import datetime as dt
import subprocess
import unittest
from unittest.mock import patch

from production_statbot_backfill import RECEIPT, invocation, require_capture
from schema_gate_common import Refused


class ProductionStatbotBackfillTests(unittest.TestCase):
    def setUp(self):
        self.env = {
            "MODE": "dry-run", "CURSOR": "resume", "MAX_ROWS": "100", "MAX_SECONDS": "120",
            "CHANNEL": "123456789012345678", "STATBOT_BACKFILL_CHANNEL_ID": "123456789012345678",
            "BEFORE": "123456789012345678", "STATBOT_BACKFILL_BEFORE": "123456789012345678",
            "TWO_DATABASE_URL": "postgres://operator.prod:fixture@prod.pg.psdb.cloud/two_bot",
            "TWO_BOT_PRODUCTION_HOST": "prod.pg.psdb.cloud",
            "TWO_BOT_PRODUCTION_DATABASE": "two_bot", "TWO_BOT_PRODUCTION_BRANCH_ID": "prod",
        }

    def test_preview_bounds_and_channel_are_checked_before_database_access(self):
        command, timeout = invocation(self.env)
        self.assertIn("--protected-history=dry-run", command)
        self.assertIn("--expected-cursor=resume", command)
        self.assertEqual(timeout, 120)
        for key, value in (("MAX_ROWS", "101"), ("MAX_SECONDS", "121"), ("CURSOR", "0"),
                           ("CHANNEL", "987654321098765432")):
            with self.subTest(key=key), self.assertRaises(Refused):
                invocation(self.env | {key: value})

    def test_apply_requires_exact_cursor_and_an_isolated_fresh_backup(self):
        env = self.env | {
            "MODE": "apply", "CURSOR": "start", "BACKUP": "fixture-backup",
            "STATBOT_BACKUP_REF": "fixture-backup",
            "STATBOT_BACKUP_AT": dt.datetime.now(dt.timezone.utc).isoformat(),
            "STATBOT_COPY_BRANCH": "copy",
            "STATBOT_COPY_DATABASE_URL": "postgres://operator.copy:fixture@copy.pg.psdb.cloud/two_bot",
        }
        command = invocation(env)[0]
        self.assertIn("--protected-history=apply", command)
        self.assertIn("--expected-cursor=start", command)
        self.assertIn("--restore-receipt=", command)
        for invalid in ({"CURSOR": "resume"}, {"STATBOT_BACKUP_AT": "2000-01-01T00:00:00Z"},
                        {"STATBOT_COPY_DATABASE_URL": self.env["TWO_DATABASE_URL"]},
                        {"BACKUP": "other-backup"}):
            with self.subTest(fields=tuple(invalid)), self.assertRaises(Refused):
                invocation(env | invalid)

    def test_restore_requires_a_receipt_and_the_isolated_backup(self):
        receipt = "2026-12-05T17:00:00.123456Z " + "a" * 64 + " 100 3"
        env = self.env | {
            "MODE": "restore", "BEFORE": "", "RESTORE_RECEIPT": receipt, "BACKUP": "fixture-backup",
            "STATBOT_BACKUP_REF": "fixture-backup", "STATBOT_COPY_BRANCH": "copy",
            "STATBOT_COPY_DATABASE_URL": "postgres://operator.copy:fixture@copy.pg.psdb.cloud/two_bot",
        }
        self.assertIn(f"--restore-receipt={receipt}", invocation(env)[0])
        for invalid in ({"RESTORE_RECEIPT": "not-a-receipt"}, {"BACKUP": ""},
                        {"STATBOT_COPY_DATABASE_URL": self.env["TWO_DATABASE_URL"]}):
            with self.subTest(fields=tuple(invalid)), self.assertRaises(Refused):
                invocation(env | invalid)
        with self.assertRaises(Refused):
            invocation(self.env | {"RESTORE_RECEIPT": receipt})

    def test_summary_accepts_each_cursor_state_and_nothing_else(self):
        receipt = "2026-12-05T17:00:00.123456Z " + "a" * 64 + " 100 3"
        for line in ("dry-run: 0 source rows, no history writes. Stored cursor: start (unset).",
                     "dry-run: 100 source rows, no history writes. Stored cursor: 1234567890123456789 (in progress).",
                     "apply: 0 source rows, no history writes. Stored cursor: 1234567890123456789 (done).",
                     "Scoped backfill restore verified.",
                     "Scoped restore rehearsed. Committed 100 source rows. New cursor: 1234567890123456789 "
                     f"(in progress). Restore receipt: {receipt}"):
            with self.subTest(line=line):
                self.assertTrue(RECEIPT.fullmatch(line))
        for line in ("dry-run: 1 source rows, no history writes.",
                     "dry-run: 1 source rows, no history writes. Stored cursor: 0 (done).",
                     "dry-run: 1 source rows, no history writes. Stored cursor: 12 (stalled).",
                     "dry-run: 1 source rows, no history writes. Stored cursor: 12 (done). author 42",
                     "dry-run: 1 source rows, no history writes. Stored cursor: start (done).",
                     f"Scoped restore rehearsed. Committed 1 source rows. Restore receipt: {receipt}"):
            with self.subTest(line=line):
                self.assertIsNone(RECEIPT.fullmatch(line))

    def test_only_a_live_production_capture_readiness_reply_passes(self):
        worker = "https://two-bot-next-production.5150.workers.dev"
        with patch("production_statbot_backfill.subprocess.run") as run:
            for body in (b'{"statbot_capture_active":false}\n200',
                         b'{"statbot_capture_active":true}\n302',
                         b'{"statbot_capture_active":false,"statbot_capture_active":true}\n200'):
                run.return_value = subprocess.CompletedProcess([], 0, stdout=body)
                with self.assertRaises(Refused):
                    require_capture(worker, 5)
            with self.assertRaises(Refused):
                require_capture("https://two-bot-next-production.example.workers.dev", 5)
            run.return_value = subprocess.CompletedProcess([], 0, stdout=b'{"statbot_capture_active":true}\n200')
            require_capture(worker, 5)
            with self.assertRaises(Refused):
                require_capture("https://two-bot-next-production.example.workers.dev", 5)
