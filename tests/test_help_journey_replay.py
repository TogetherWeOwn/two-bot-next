import copy
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
HELP_VERIFICATION_DIR = ROOT / "verification" / "help"
if str(HELP_VERIFICATION_DIR) not in sys.path:
    sys.path.insert(0, str(HELP_VERIFICATION_DIR))
if str(ROOT / "scripts") not in sys.path:
    sys.path.insert(0, str(ROOT / "scripts"))

import replay  # noqa: E402
import staging_automation_read_smoke as fenced  # noqa: E402
import staging_help_embed_smoke as embed_smoke  # noqa: E402
import test_staging_help_embed_smoke as embed_smoke_tests  # noqa: E402


class HelpJourneyReplayTests(unittest.TestCase):
    def setUp(self) -> None:
        guard = mock.patch.object(
            urllib.request.OpenerDirector,
            "open",
            side_effect=AssertionError("network access is forbidden in offline replay tests"),
        )
        guard.start()
        self.addCleanup(guard.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.evidence_path = self.dir / "evidence.json"
        self.base_transcript = json.loads(
            replay.DEFAULT_TRANSCRIPT_PATH.read_text(encoding="utf-8")
        )

    def write_json(self, name: str, payload: object) -> Path:
        path = self.dir / name
        path.write_text(json.dumps(payload), encoding="utf-8")
        return path

    def run_cli(
        self,
        transcript: object | None = None,
        *,
        raw_text: str | None = None,
        rust_payloads: Path | None = None,
    ) -> tuple[int, str, dict]:
        transcript_path = self.dir / "transcript.json"
        if raw_text is not None:
            transcript_path.write_text(raw_text, encoding="utf-8")
        else:
            data = self.base_transcript if transcript is None else transcript
            transcript_path.write_text(json.dumps(data), encoding="utf-8")
        argv = [
            "--transcript",
            str(transcript_path),
            "--evidence",
            str(self.evidence_path),
        ]
        if rust_payloads is not None:
            argv += ["--rust-payloads", str(rust_payloads)]
        out = io.StringIO()
        with redirect_stdout(out), redirect_stderr(out):
            code = replay.main(argv)
        evidence = json.loads(self.evidence_path.read_text(encoding="utf-8"))
        return code, out.getvalue(), evidence

    def test_happy_path_member_help_and_rank_passes(self) -> None:
        code, out, evidence = self.run_cli()
        self.assertEqual(0, code)
        self.assertIn("VERDICT PASS", out)
        self.assertEqual("PASS", evidence["verdict"])
        self.assertTrue(evidence["mock"])
        self.assertEqual("offline-replay", evidence["mode"])
        self.assertEqual("member", evidence["actor_role"])
        self.assertEqual("staging-synthetic", evidence["guild_scope"])
        self.assertEqual(2, len(evidence["steps"]))
        self.assertEqual(["/help", "/rank"], [step["command"] for step in evidence["steps"]])
        self.assertEqual([1, 1], [step["reply_count"] for step in evidence["steps"]])
        self.assertEqual(["pass", "pass"], [step["result"] for step in evidence["steps"]])
        self.assertTrue(evidence["unverified"])

    def test_multipage_help_footer_is_accepted(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][0]["replies"][0]["embeds"][0]["footer"]["text"] = (
            "Together We Own · Help · Page 1 of 3"
        )
        code, _, evidence = self.run_cli(data)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

    def test_negative_missing_response_on_help_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][0]["replies"] = []
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertEqual(0, evidence["steps"][0]["reply_count"])
        self.assertIn(
            replay.ViolationCode.MISSING_RESPONSE.value,
            evidence["steps"][0]["violations"],
        )

    def test_negative_missing_response_on_followup_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][1]["replies"] = []
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertEqual(0, evidence["steps"][1]["reply_count"])
        self.assertIn(
            replay.ViolationCode.MISSING_RESPONSE.value,
            evidence["steps"][1]["violations"],
        )

    def test_negative_duplicate_response_on_help_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        first = data["steps"][0]["replies"][0]
        data["steps"][0]["replies"] = [first, copy.deepcopy(first)]
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertEqual(2, evidence["steps"][0]["reply_count"])
        self.assertIn(
            replay.ViolationCode.DUPLICATE_RESPONSE.value,
            evidence["steps"][0]["violations"],
        )

    def test_negative_duplicate_response_on_followup_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        first = data["steps"][1]["replies"][0]
        data["steps"][1]["replies"] = [first, copy.deepcopy(first)]
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertEqual(2, evidence["steps"][1]["reply_count"])
        self.assertIn(
            replay.ViolationCode.DUPLICATE_RESPONSE.value,
            evidence["steps"][1]["violations"],
        )

    def test_negative_admin_only_commands_unavailable_to_member_fail(self) -> None:
        for command in ("ban", "command", "welcome-preview", "attendance"):
            with self.subTest(command=command):
                data = copy.deepcopy(self.base_transcript)
                data["steps"][1]["command"] = command
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE.value,
                    evidence["steps"][1]["violations"],
                )

    def test_negative_unpublished_or_unmapped_commands_fail(self) -> None:
        for command in ("templateassistant", "nonexistent-command"):
            with self.subTest(command=command):
                data = copy.deepcopy(self.base_transcript)
                data["steps"][1]["command"] = command
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.COMMAND_NOT_PUBLISHED.value,
                    evidence["steps"][1]["violations"],
                )

    def test_negative_followup_not_listed_in_help_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][0]["replies"][0]["embeds"][0]["fields"][0]["value"] = "/rank"
        data["steps"][1]["command"] = "leaderboard"
        data["steps"][1]["replies"][0]["content"] = "**TWO XP Leaderboard**\n**1.** Synthetic"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.FOLLOWUP_NOT_LISTED_IN_HELP.value,
            evidence["steps"][1]["violations"],
        )

    def test_negative_help_listing_admin_command_without_permission_hint_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][0]["replies"][0]["embeds"][0]["fields"][0]["value"] = "/rank · /ban"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE.value,
            evidence["steps"][0]["violations"],
        )

    def test_negative_wrong_rank_result_and_reply_envelope_fail(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][1]["replies"][0]["content"] = "Unexpected non-rank reply"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            evidence["steps"][1]["violations"],
        )

        non_ephemeral = copy.deepcopy(self.base_transcript)
        non_ephemeral["steps"][0]["replies"][0]["ephemeral"] = False
        code, _, evidence = self.run_cli(non_ephemeral)
        self.assertEqual(1, code)
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            evidence["steps"][0]["violations"],
        )

        unsuppressed = copy.deepcopy(self.base_transcript)
        unsuppressed["steps"][1]["replies"][0]["allowed_mentions"]["parse"] = ["users"]
        code, _, evidence = self.run_cli(unsuppressed)
        self.assertEqual(1, code)
        self.assertIn(
            replay.ViolationCode.FORBIDDEN_OUTPUT.value,
            evidence["steps"][1]["violations"],
        )

    def test_negative_help_brand_mismatch_fails(self) -> None:
        mutations = {
            "wrong color": lambda e: e.__setitem__("color", 0x123456),
            "wrong icon url": lambda e: e["footer"].__setitem__(
                "icon_url", "https://example.invalid/wrong.png"
            ),
            "invalid page footer": lambda e: e["footer"].__setitem__(
                "text", "Together We Own · Help · Page 2 of 2"
            ),
            "unexpected author": lambda e: e.__setitem__("author", {"name": "unexpected"}),
        }
        for label, mutate in mutations.items():
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                mutate(data["steps"][0]["replies"][0]["embeds"][0])
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertIn(
                    replay.ViolationCode.HELP_BRAND_MISMATCH.value,
                    evidence["steps"][0]["violations"],
                )

    def test_negative_empty_reply_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][1]["replies"][0]["content"] = "   \n  "
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertIn(
            replay.ViolationCode.EMPTY_RESPONSE.value,
            evidence["steps"][1]["violations"],
        )

    def test_negative_forbidden_output_fails_without_echoing_sentinel(self) -> None:
        blocked_sentinel = "RAW_SECRET_SENTINEL_never_echo_42"
        prefix_sentinel = "gh" + "p_SyntheticPayloadNeverEcho42"
        cases = {
            "blocked sentinel": blocked_sentinel,
            "prefix sentinel": prefix_sentinel,
            "live guild id": fenced.LIVE_GUILD_ID,
            "mass mention": "Notice @everyone about rank",
            "panic text": "thread panicked at src/main.rs:1",
        }
        for label, bad_text in cases.items():
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                data["steps"][1]["replies"][0]["content"] += "\n" + bad_text
                code, out, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertIn(
                    replay.ViolationCode.FORBIDDEN_OUTPUT.value,
                    evidence["steps"][1]["violations"],
                )
                self.assertNotIn(blocked_sentinel, out)
                self.assertNotIn(blocked_sentinel, json.dumps(evidence))
                self.assertNotIn(prefix_sentinel, out)
                self.assertNotIn(prefix_sentinel, json.dumps(evidence))

    def test_fences_refuse_live_guild_and_invalid_inputs(self) -> None:
        cases = {
            "live guild": lambda d: d.__setitem__("guild_id", fenced.LIVE_GUILD_ID),
            "other guild": lambda d: d.__setitem__("guild_id", "9999999999999999999"),
            "wrong app": lambda d: d.__setitem__("application_id", "1111111111111111111"),
            "bad sha": lambda d: d.__setitem__("build_sha", "not-a-sha"),
            "non-offline mode": lambda d: d.__setitem__("mode", "live-staging"),
            "numeric member id": lambda d: d["actor"].__setitem__("alias", "123456789012345678"),
        }
        for label, mutate in cases.items():
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                mutate(data)
                code, out, evidence = self.run_cli(data)
                self.assertEqual(2, code)
                self.assertIn("REFUSED", out)
                self.assertEqual("REFUSED", evidence["verdict"])
                self.assertEqual([], evidence["steps"])

    def test_duplicate_json_keys_are_refused(self) -> None:
        raw = '{"schema_version": 1, "schema_version": 1}'
        code, out, evidence = self.run_cli(raw_text=raw)
        self.assertEqual(2, code)
        self.assertIn("REFUSED", out)
        self.assertEqual("REFUSED", evidence["verdict"])

    def test_rust_payload_bundle_cross_check(self) -> None:
        bundle = embed_smoke_tests.payloads()
        bundle["embeds"]["help"]["fields"] = [
            {"name": "Leveling", "value": "/rank · /leaderboard"},
        ]
        good_path = self.write_json("rust-payloads-good.json", bundle)
        code, _, evidence = self.run_cli(rust_payloads=good_path)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

        bad_bundle = copy.deepcopy(bundle)
        bad_bundle["expected"]["help"]["color"] = 0x000001
        bad_path = self.write_json("rust-payloads-bad.json", bad_bundle)
        code, _, evidence = self.run_cli(rust_payloads=bad_path)
        self.assertEqual(2, code)
        self.assertEqual("REFUSED", evidence["verdict"])

    def test_journey_map_stays_aligned_with_repo_inventory(self) -> None:
        journey_map = replay.load_journey_map()
        inventory = replay.load_inventory()
        self.assertEqual(
            fenced.STAGING_GUILD_ID,
            journey_map["fences"]["staging_guild_id"],
        )
        self.assertEqual(
            fenced.LIVE_GUILD_ID,
            journey_map["fences"]["forbidden_live_guild_id"],
        )
        self.assertEqual(
            fenced.STAGING_APPLICATION_ID,
            journey_map["fences"]["staging_application_id"],
        )
        for cmd in ("help", "rank"):
            self.assertIn(cmd, inventory)
            self.assertTrue(inventory[cmd].published)
            self.assertIsNone(inventory[cmd].default_member_permissions)
        for artifact in journey_map["reused_artifacts"]:
            self.assertTrue((ROOT / artifact).is_file(), f"missing artifact: {artifact}")
        self.assertEqual(embed_smoke.SCHEMA, "help_embed_smoke.v3")


if __name__ == "__main__":
    unittest.main()
