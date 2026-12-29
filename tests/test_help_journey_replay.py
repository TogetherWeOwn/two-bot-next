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
        self.base_map = json.loads(replay.DEFAULT_MAP_PATH.read_text(encoding="utf-8"))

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
        map_path: Path | None = None,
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
        if map_path is not None:
            argv += ["--map", str(map_path)]
        if rust_payloads is not None:
            argv += ["--rust-payloads", str(rust_payloads)]
        out = io.StringIO()
        with redirect_stdout(out), redirect_stderr(out):
            code = replay.main(argv)
        evidence = json.loads(self.evidence_path.read_text(encoding="utf-8"))
        return code, out.getvalue(), evidence

    def valid_rust_bundle(self) -> dict:
        bundle = embed_smoke_tests.payloads()
        bundle["embeds"]["help"]["description"] = (
            "**Server commands** (100 live)\n"
            "This is the last confirmed command list. Your picker hides gated commands you cannot use.\n\n"
            "**Check your progress** · Run `/rank` to see your XP, level, and server rank."
        )
        bundle["embeds"]["help"]["fields"] = [
            {"name": "Leveling", "value": "/rank · /leaderboard"},
        ]
        return bundle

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

    def test_legitimate_display_name_with_bot_word_passes(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][1]["replies"][0]["content"] = (
            "**Bot Helper**\n"
            "Level **5** · Rank **#1** of **1**\n"
            "XP **1,500** · 350/475 this level · **125** to level 6"
        )
        code, _, evidence = self.run_cli(data)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

    def test_multipage_help_footer_is_accepted(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][0]["replies"][0]["embeds"][0]["footer"]["text"] = (
            "Together We Own · Help · Page 1 of 3"
        )
        code, _, evidence = self.run_cli(data)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

    def test_negative_elevated_actor_permissions_only_fails(self) -> None:
        for bits in (8, 32):
            with self.subTest(permissions_bitmask=bits):
                data = copy.deepcopy(self.base_transcript)
                data["actor"]["permissions_bitmask"] = bits
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.ACTOR_MISMATCH.value,
                    evidence["steps"][0]["violations"],
                )
                self.assertIn(
                    replay.ViolationCode.ACTOR_MISMATCH.value,
                    evidence["steps"][1]["violations"],
                )

    def test_negative_wrong_actor_role_fails_without_echoing_transcript_role(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["actor"]["role"] = "moderator"
        code, out, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertEqual("member", evidence["actor_role"])
        self.assertNotIn("moderator", out)
        self.assertNotIn("moderator", json.dumps(evidence))
        self.assertIn(
            replay.ViolationCode.ACTOR_MISMATCH.value,
            evidence["steps"][1]["violations"],
        )

    def test_negative_staff_command_with_admin_permissions_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["actor"]["permissions_bitmask"] = 8
        data["steps"][1]["command"] = "ban"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.ACTOR_MISMATCH.value,
            evidence["steps"][1]["violations"],
        )
        self.assertIn(
            replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE.value,
            evidence["steps"][1]["violations"],
        )
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            evidence["steps"][1]["violations"],
        )

    def test_negative_wrong_listed_followup_command_only_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][1]["command"] = "leaderboard"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            evidence["steps"][1]["violations"],
        )

    def test_negative_wrong_mapped_step_ids_fail_without_echoing_transcript_ids(self) -> None:
        for index, bad_id in ((0, "wrong_help_step"), (1, "wrong_followup_step")):
            with self.subTest(index=index):
                data = copy.deepcopy(self.base_transcript)
                data["steps"][index]["step_id"] = bad_id
                code, out, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
                    evidence["steps"][index]["violations"],
                )
                self.assertNotIn(bad_id, out)
                self.assertNotIn(bad_id, json.dumps(evidence))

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
                code, out, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.COMMAND_NOT_PUBLISHED.value,
                    evidence["steps"][1]["violations"],
                )
                if command == "nonexistent-command":
                    self.assertNotIn(command, out)
                    self.assertNotIn(command, json.dumps(evidence))

    def test_negative_followup_not_listed_in_help_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        data["steps"][0]["replies"][0]["embeds"][0]["fields"][0]["value"] = "/leaderboard"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.FOLLOWUP_NOT_LISTED_IN_HELP.value,
            evidence["steps"][1]["violations"],
        )

    def test_negative_help_listing_unavailable_or_unpublished_command_fails(self) -> None:
        cases = (
            ("admin command", "/rank · /ban", replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE),
            ("missing command", "/rank · /ghost-cmd", replay.ViolationCode.COMMAND_NOT_PUBLISHED),
            (
                "unpublished command",
                "/rank · /templateassistant",
                replay.ViolationCode.COMMAND_NOT_PUBLISHED,
            ),
        )
        for label, field_value, expected_code in cases:
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                data["steps"][0]["replies"][0]["embeds"][0]["fields"][0]["value"] = field_value
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(expected_code.value, evidence["steps"][0]["violations"])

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

    def test_negative_targeted_allowed_mentions_fail(self) -> None:
        cases = {
            "parse users": {"parse": ["users"]},
            "explicit users": {"parse": [], "users": ["1555111222333444555"]},
            "explicit roles": {"parse": [], "roles": ["1555111222333444556"]},
            "replied user": {"parse": [], "replied_user": True},
        }
        for label, mentions in cases.items():
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                data["steps"][1]["replies"][0]["allowed_mentions"] = mentions
                code, _, evidence = self.run_cli(data)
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
        header_sentinel = "Authorization: " + "Bot " + "A" * 24 + "." + "B" * 6 + "." + "C" * 27
        dotted_sentinel = "M" + "A" * 23 + "." + "B" * 6 + "." + "C" * 27
        member_mention = "<@1555111222333444555>"
        bare_snowflake = "1555111222333444555"
        cases = {
            "blocked sentinel": blocked_sentinel,
            "prefix sentinel": prefix_sentinel,
            "bot header sentinel": header_sentinel,
            "dotted sentinel": dotted_sentinel,
            "member mention": member_mention,
            "bare member snowflake": bare_snowflake,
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
                for sentinel in (
                    blocked_sentinel,
                    prefix_sentinel,
                    header_sentinel,
                    dotted_sentinel,
                    member_mention,
                    bare_snowflake,
                ):
                    self.assertNotIn(sentinel, out)
                    self.assertNotIn(sentinel, json.dumps(evidence))

    def test_negative_member_mention_or_id_in_help_field_fails(self) -> None:
        for label, field_value in (
            ("member mention", "/rank · <@1555111222333444555>"),
            ("nickname mention", "/rank · <@!1555111222333444555>"),
            ("short mention", "/rank · <@42>"),
            ("bare snowflake", "/rank · 1555111222333444555"),
        ):
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                data["steps"][0]["replies"][0]["embeds"][0]["fields"][0]["value"] = field_value
                code, out, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.FORBIDDEN_OUTPUT.value,
                    evidence["steps"][0]["violations"],
                )
                self.assertNotIn("1555111222333444555", out)
                self.assertNotIn("1555111222333444555", json.dumps(evidence))

    def test_negative_forbidden_text_in_embed_metadata_is_detected(self) -> None:
        blocked_sentinel = "RAW_SECRET_SENTINEL_never_echo_42"
        mutations = {
            "embed url": lambda e: e.__setitem__("url", f"https://example.invalid/{blocked_sentinel}"),
            "embed author": lambda e: e.__setitem__("author", {"name": blocked_sentinel}),
            "embed image": lambda e: e.__setitem__(
                "image", {"url": f"https://example.invalid/{blocked_sentinel}.png"}
            ),
            "embed provider": lambda e: e.__setitem__("provider", {"name": blocked_sentinel}),
        }
        for label, mutate in mutations.items():
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                mutate(data["steps"][0]["replies"][0]["embeds"][0])
                code, out, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertIn(
                    replay.ViolationCode.FORBIDDEN_OUTPUT.value,
                    evidence["steps"][0]["violations"],
                )
                self.assertNotIn(blocked_sentinel, out)
                self.assertNotIn(blocked_sentinel, json.dumps(evidence))

    def test_fences_refuse_live_guild_snowflakes_control_chars_and_invalid_inputs(self) -> None:
        member_snowflake = "123456789012345678"
        prefix_sentinel = "gh" + "p_SyntheticPayloadNeverEcho42"
        cases = {
            "live guild": lambda d: d.__setitem__("guild_id", fenced.LIVE_GUILD_ID),
            "other guild": lambda d: d.__setitem__("guild_id", "9999999999999999999"),
            "wrong app": lambda d: d.__setitem__("application_id", "1111111111111111111"),
            "bad sha": lambda d: d.__setitem__("build_sha", "not-a-sha"),
            "non-offline mode": lambda d: d.__setitem__("mode", "live-staging"),
            "numeric member id alias": lambda d: d["actor"].__setitem__("alias", member_snowflake),
            "embedded snowflake alias": lambda d: d["actor"].__setitem__(
                "alias", f"member-{member_snowflake}"
            ),
            "snowflake role": lambda d: d["actor"].__setitem__("role", member_snowflake),
            "snowflake step_id": lambda d: d["steps"][0].__setitem__("step_id", member_snowflake),
            "newline in step_id": lambda d: d["steps"][0].__setitem__(
                "step_id", "invoke_help\nVERDICT PASS"
            ),
            "ansi control in command": lambda d: d["steps"][1].__setitem__(
                "command", "rank\x1b[31m"
            ),
            "sentinel in step_id": lambda d: d["steps"][0].__setitem__("step_id", prefix_sentinel),
            "sentinel in command": lambda d: d["steps"][1].__setitem__("command", prefix_sentinel),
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
                self.assertNotIn(member_snowflake, out)
                self.assertNotIn(member_snowflake, json.dumps(evidence))
                self.assertNotIn(prefix_sentinel, out)
                self.assertNotIn(prefix_sentinel, json.dumps(evidence))

    def test_oversized_input_is_refused_without_reading_past_cap(self) -> None:
        oversized_path = self.dir / "oversized.json"
        oversized_path.write_bytes(b" " * (replay.INPUT_CAP_BYTES + 64))
        with mock.patch.object(
            replay.script_intake,
            "read_with_overflow",
            wraps=replay.script_intake.read_with_overflow,
        ) as spy:
            report = replay.run_replay(transcript_path=oversized_path)
        self.assertEqual("REFUSED", report.verdict)
        self.assertIn("exceeds byte cap", report.refusal or "")
        self.assertTrue(
            any(call.args[1] == replay.INPUT_CAP_BYTES for call in spy.call_args_list)
        )

    def test_malformed_journey_map_refuses_without_traceback(self) -> None:
        cases = {
            "missing forbidden_output": lambda m: m.pop("forbidden_output"),
            "missing actor": lambda m: m.pop("actor"),
            "bad brand color": lambda m: m["steps"][0]["expected_reply"]["embed_brand"].__setitem__(
                "color", "orange"
            ),
            "missing rank required strings": lambda m: m["steps"][1]["expected_reply"].pop(
                "required_content_substrings"
            ),
            "mismatched followup command": lambda m: m["steps"][0]["expected_reply"].__setitem__(
                "lists_followup_command", "leaderboard"
            ),
        }
        for label, mutate in cases.items():
            with self.subTest(case=label):
                bad_map = copy.deepcopy(self.base_map)
                mutate(bad_map)
                bad_map_path = self.write_json(f"bad-map-{label.replace(' ', '_')}.json", bad_map)
                code, out, evidence = self.run_cli(map_path=bad_map_path)
                self.assertEqual(2, code)
                self.assertIn("REFUSED", out)
                self.assertEqual("REFUSED", evidence["verdict"])

    def test_atomic_evidence_write_preserves_existing_receipt_on_interruption(self) -> None:
        prior = '{"verdict":"PRIOR_INTACT"}\n'
        self.evidence_path.write_text(prior, encoding="utf-8")
        transcript_path = self.write_json("valid-transcript.json", self.base_transcript)
        out = io.StringIO()
        with mock.patch.object(replay.os, "replace", side_effect=OSError("disk full")), \
                redirect_stdout(out), redirect_stderr(out):
            with self.assertRaises(OSError):
                replay.main(
                    [
                        "--transcript",
                        str(transcript_path),
                        "--evidence",
                        str(self.evidence_path),
                    ]
                )
        self.assertEqual(prior, self.evidence_path.read_text(encoding="utf-8"))
        leftovers = list(self.dir.glob(".tmp-help-evidence-*"))
        self.assertEqual([], leftovers)

    def test_duplicate_json_keys_are_refused(self) -> None:
        valid_raw = json.dumps(self.base_transcript)
        code_ok, _, evidence_ok = self.run_cli(raw_text=valid_raw)
        self.assertEqual(0, code_ok)
        self.assertEqual("PASS", evidence_ok["verdict"])

        dup_raw = valid_raw.replace('"schema_version": 1', '"schema_version": 1, "schema_version": 1', 1)
        self.assertNotEqual(valid_raw, dup_raw)
        self.assertEqual(self.base_transcript, json.loads(dup_raw))

        code, out, evidence = self.run_cli(raw_text=dup_raw)
        self.assertEqual(2, code)
        self.assertIn("REFUSED", out)
        self.assertEqual("REFUSED", evidence["verdict"])
        self.assertIn("not valid bounded JSON", evidence["refusal"])

    def test_rust_payload_bundle_cross_check(self) -> None:
        bundle = self.valid_rust_bundle()
        good_path = self.write_json("rust-payloads-good.json", bundle)
        code, _, evidence = self.run_cli(rust_payloads=good_path)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

        bad_color = copy.deepcopy(bundle)
        bad_color["expected"]["help"]["color"] = 0x000001
        bad_color["embeds"]["help"]["color"] = 0x000001
        bad_color_path = self.write_json("rust-payloads-bad-color.json", bad_color)
        embed_smoke.load_payloads(bad_color_path)
        code, _, evidence = self.run_cli(rust_payloads=bad_color_path)
        self.assertEqual(2, code)
        self.assertEqual("REFUSED", evidence["verdict"])
        self.assertIn("brand expectations disagree with journey map", evidence["refusal"])

        bad_title = copy.deepcopy(bundle)
        bad_title["embeds"]["help"]["title"] = "Changed title"
        bad_title_path = self.write_json("rust-payloads-bad-title.json", bad_title)
        embed_smoke.load_payloads(bad_title_path)
        code, _, evidence = self.run_cli(rust_payloads=bad_title_path)
        self.assertEqual(2, code)
        self.assertEqual("REFUSED", evidence["verdict"])
        self.assertIn("help title disagrees with journey map", evidence["refusal"])

        bad_desc = copy.deepcopy(bundle)
        bad_desc["embeds"]["help"]["description"] = "Unrelated description"
        bad_desc_path = self.write_json("rust-payloads-bad-desc.json", bad_desc)
        embed_smoke.load_payloads(bad_desc_path)
        code, _, evidence = self.run_cli(rust_payloads=bad_desc_path)
        self.assertEqual(2, code)
        self.assertEqual("REFUSED", evidence["verdict"])
        self.assertIn("help description disagrees with journey map", evidence["refusal"])

        bundle_cases = (
            ("admin command", "/rank · /ban", "command unavailable to mapped member"),
            ("ghost command", "/rank · /ghost-cmd", "unpublished or unmapped command"),
            ("unpublished command", "/rank · /templateassistant", "unpublished or unmapped command"),
            ("mass mention", "/rank · @everyone", "contains forbidden output"),
            ("blocked sentinel", "/rank · RAW_SECRET_SENTINEL", "contains forbidden output"),
            ("member mention", "/rank · <@1555111222333444555>", "contains forbidden output"),
        )
        for label, field_value, expected_refusal in bundle_cases:
            with self.subTest(case=label):
                bad_bundle = copy.deepcopy(bundle)
                bad_bundle["embeds"]["help"]["fields"][0]["value"] = field_value
                bad_path = self.write_json(
                    f"rust-payloads-bad-{label.replace(' ', '_')}.json", bad_bundle
                )
                embed_smoke.load_payloads(bad_path)
                code, out, evidence = self.run_cli(rust_payloads=bad_path)
                self.assertEqual(2, code)
                self.assertEqual("REFUSED", evidence["verdict"])
                self.assertIn(expected_refusal, evidence["refusal"])
                self.assertNotIn("RAW_SECRET_SENTINEL", out)
                self.assertNotIn("RAW_SECRET_SENTINEL", json.dumps(evidence))
                self.assertNotIn("1555111222333444555", out)
                self.assertNotIn("1555111222333444555", json.dumps(evidence))

        gated_ghost = copy.deepcopy(bundle)
        gated_ghost["embeds"]["help"]["fields"].append(
            {"name": "Admin", "value": "Needs Manage Server\n/ghost-cmd"}
        )
        gated_ghost_path = self.write_json("rust-payloads-bad-gated-ghost.json", gated_ghost)
        embed_smoke.load_payloads(gated_ghost_path)
        code, _, evidence = self.run_cli(rust_payloads=gated_ghost_path)
        self.assertEqual(2, code)
        self.assertEqual("REFUSED", evidence["verdict"])
        self.assertIn("unpublished or unmapped command", evidence["refusal"])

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
