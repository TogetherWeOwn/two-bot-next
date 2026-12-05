"""Offline regression tests for recipient validation and inventory encryption."""

import base64
import hashlib
import json
from pathlib import Path
import ssl
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import staging_recovery_capture as capture


class StagingRecoveryCaptureTests(unittest.TestCase):
    def test_only_absent_pre_0482_table_can_be_missing_from_inventory(self):
        table = "public.live_sequence_watermarks"
        for missing, absent, version, allowed in (
            ([], [], 482, True),
            ([table], [table], 481, True),
            ([table], [table], 482, False),
            ([table], [], 481, False),
            ([table], [table], "482", False),
            (["public.events"], ["public.events"], 481, False),
            (["public.events", table], ["public.events", table], 481, False),
        ):
            with self.subTest(missing=missing, absent=absent, version=version):
                self.assertEqual(capture.expected_objects_covered({
                    "missing_expected": missing, "absent_expected": absent,
                    "cutover_ledger": [{"version": version}],
                }), allowed)

    def test_only_absent_objects_of_pending_migrations_can_be_missing(self):
        seeding = "public.voice_seeding_daily"
        steam = "public.steam_member_links"
        retired = "public.refuse_runtime_history_write()"
        for missing, absent, cutover, store, allowed in (
            ([retired, steam, seeding], [retired, steam, seeding], [482], [478], True),
            ([seeding], [seeding], [482, 483], [478], False),
            ([seeding], [seeding], [482, 484], [478], False),
            ([seeding], [], [482], [478], False),
            ([steam], [steam], [482, 496], [478], False),
            ([retired], [retired], [482, 490], [478], True),
            ([retired], [retired], [482], [478, 490], False),
            (["public.events"], ["public.events"], [482], [478], False),
        ):
            with self.subTest(missing=missing, absent=absent, cutover=cutover, store=store):
                self.assertEqual(capture.expected_objects_covered({
                    "missing_expected": missing, "absent_expected": absent,
                    "cutover_ledger": [{"version": version} for version in cutover],
                    "store_ledger": [{"version": version} for version in store],
                }), allowed)

    def test_gateway_funnel_function_is_required_after_0503(self):
        funnel = "public.gateway_apply_funnel()"
        for absent, version, covered in (
            ([funnel], 502, True),
            ([funnel], 503, False),
            ([], 502, False),
        ):
            with self.subTest(absent=absent, version=version):
                self.assertEqual(capture.expected_objects_covered({
                    "missing_expected": [funnel],
                    "absent_expected": absent,
                    "cutover_ledger": [{"version": version}],
                    "store_ledger": [{"version": 490}],
                }), covered)

    def test_shipped_pin_matches_staging_recipient_certificate(self):
        cert = Path(__file__).with_name("fixtures") / "staging_recovery_recipient.pem"
        der = ssl.PEM_cert_to_DER_cert(cert.read_text(encoding="ascii"))
        self.assertEqual(hashlib.sha256(der).hexdigest(), capture.RECIPIENT_SHA256)

    def test_gateway_table_lock_function_is_required_after_0504(self):
        helper = "public.gateway_lock_funnel_tables()"
        for version, covered in ((503, True), (504, False)):
            with self.subTest(version=version):
                self.assertEqual(capture.expected_objects_covered({
                    "missing_expected": [helper],
                    "absent_expected": [helper],
                    "cutover_ledger": [{"version": version}],
                }), covered)

    def test_unreviewed_certificate_refuses_before_database_access(self):
        with patch.dict(capture.os.environ, {"RECOVERY_RECIPIENT": "YQ=="}, clear=True), \
                patch.object(capture, "database_target") as database_target:
            self.assertEqual(capture.main(), 1)
            database_target.assert_not_called()

    def test_music_tables_are_required_after_0505(self):
        tables = [
            "public.music_favorites",
            "public.music_member_settings",
            "public.music_member_erasure_fences",
        ]
        for version, covered in ((504, True), (505, False)):
            with self.subTest(version=version):
                self.assertEqual(capture.expected_objects_covered({
                    "missing_expected": tables,
                    "absent_expected": tables,
                    "cutover_ledger": [{"version": version}],
                }), covered)

    def test_guild_event_tools_is_required_after_0506(self):
        table = "public.guild_event_tools"
        for version, covered in ((505, True), (506, False)):
            with self.subTest(version=version):
                self.assertEqual(capture.expected_objects_covered({
                    "missing_expected": [table],
                    "absent_expected": [table],
                    "cutover_ledger": [{"version": version}],
                }), covered)

    def test_music_history_is_required_after_0507(self):
        table = "public.music_play_history"
        for version, covered in ((506, True), (507, False)):
            with self.subTest(version=version):
                self.assertEqual(capture.expected_objects_covered({
                    "missing_expected": [table],
                    "absent_expected": [table],
                    "cutover_ledger": [{"version": version}],
                }), covered)

    def test_pinned_recipient_capture_round_trip(self):
        with tempfile.TemporaryDirectory() as directory:
            key = Path(directory) / "key.pem"
            cert = Path(directory) / "cert.pem"
            subprocess.run(
                ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-noenc", "-days", "1",
                 "-subj", "/CN=test-recipient", "-keyout", key, "-out", cert],
                capture_output=True, check=True,
            )
            der = ssl.PEM_cert_to_DER_cert(cert.read_text())
            pin = hashlib.sha256(der).hexdigest()
            target = {"host": "staging.example", "database": "two_bot", "branch_id": "fixture"}
            source = "a" * 40
            inventory = {
                "database": {"name": target["database"]}, "role": capture.DB_ROLE,
                "missing_expected": ["public.live_sequence_watermarks"],
                "absent_expected": ["public.live_sequence_watermarks"], "unsupported": False,
                "cutover_ledger": [{"version": 481}], "store_ledger": [{"version": 478}],
                "relations": ["x" * 140_000],
            }
            csv_record = '"' + json.dumps(inventory).replace('"', '""') + '"\n'
            env = {"RECOVERY_RECIPIENT": base64.b64encode(der).decode(),
                   capture.BRANCH_ENV: target["branch_id"], "GITHUB_SHA": source}
            artifact = Path(directory) / "staging-recovery.cms"
            with (patch.dict(capture.os.environ, env, clear=True),
                  patch.object(capture, "RECIPIENT_SHA256", pin),
                  patch.object(capture, "CAPTURE", artifact),
                  patch.object(capture, "database_target", return_value=({}, target["host"], target["database"])),
                  patch.object(capture, "psql_environment", return_value={}),
                  patch.object(capture, "run_psql", return_value=csv_record) as read_inventory,
                  patch("builtins.print") as receipt):
                self.assertEqual(capture.main(), 0)
            read_inventory.assert_called_once()

            encrypted = artifact.read_bytes()
            self.assertNotIn(b"x" * 140_000, encrypted)
            decrypted = subprocess.run(
                ["openssl", "cms", "-decrypt", "-inform", "DER", "-recip", cert, "-inkey", key],
                input=encrypted, capture_output=True, check=True,
            )
            self.assertEqual(json.loads(decrypted.stdout), {**inventory, "target": target, "workflow_sha": source})
            receipt.assert_called_once_with(f"Plaintext SHA-256: {hashlib.sha256(decrypted.stdout).hexdigest()}")
