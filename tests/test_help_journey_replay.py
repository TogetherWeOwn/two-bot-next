from __future__ import annotations

from collections.abc import Callable
from contextlib import redirect_stderr, redirect_stdout
import copy
import io
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from typing import TypeAlias
import unittest
from unittest import mock
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))
if str(ROOT / "scripts") not in sys.path:
    sys.path.insert(0, str(ROOT / "scripts"))

import script_intake  # noqa: E402
import staging_automation_read_smoke as fenced  # noqa: E402
import staging_help_embed_smoke as embed_smoke  # noqa: E402
from verification.help import replay  # noqa: E402

MutableJson: TypeAlias = (
    None | bool | int | float | str | list["MutableJson"] | dict[str, "MutableJson"]
)
MutableJsonObject: TypeAlias = dict[str, MutableJson]

EXPECTED_FOOTER_BASE = "Together We Own"
EXPECTED_ICON_URL = (
    "https://imagedelivery.net/cNVnKlHCCMxI9vqDkwBbUQ/"
    "two-icon1-dark512-4469ca165f03/public"
)
RUST_ROW_CONTRACTS: dict[str, tuple[int, str, bool, str]] = {
    "help": (0xFF9C36, "Help · Page 1 of 2", True, "Example discovery"),
    "help_topic": (0xFF9C36, "Help", True, "Example topic"),
    "help_warn": (0xF2C14E, "Help", True, "Example expired page"),
    "help_error": (0xFF7A6B, "Help", True, "Example build failure"),
    "announcement": (0xFF9C36, "Announcements", True, "Example announcement"),
    "echo": (0x9D6AFF, "Echo", True, "Example Echo"),
    "rsvp_ok": (0x5FD39A, "Events", False, "Example RSVP saved"),
    "rsvp_error": (0xFF7A6B, "Events", False, "Example RSVP failed"),
    "voice_ok": (0x5FD39A, "Voice", False, "Example room updated"),
    "voice_warn": (0xF2C14E, "Voice", False, "Example room still updating"),
    "voice_error": (0xFF7A6B, "Voice", False, "Example room update failed"),
}


def _to_mutable(value: script_intake.JsonValue) -> MutableJson:
    if isinstance(value, script_intake.JsonObject):
        return {
            key: _to_mutable(script_intake.optional_value(value, key))
            for key in script_intake.field_names(value)
        }
    if isinstance(value, list):
        return [_to_mutable(item) for item in value]
    return value


def _obj(value: MutableJson) -> MutableJsonObject:
    if not isinstance(value, dict):
        raise AssertionError(f"expected JSON object, got {type(value).__name__}")
    return value


def _lst(value: MutableJson) -> list[MutableJson]:
    if not isinstance(value, list):
        raise AssertionError(f"expected JSON list, got {type(value).__name__}")
    return value


def _parse_evidence(raw_text: str) -> replay.ReplayEvidenceRecord:
    root = script_intake.expect_object(script_intake.parse_json(raw_text), label="evidence")
    steps_raw = script_intake.require_list(root, "steps", label="evidence")
    steps: list[replay.StepEvidenceRecord] = []
    for index, item in enumerate(steps_raw):
        step_obj = script_intake.expect_object(item, label=f"evidence.steps[{index}]")
        step: replay.StepEvidenceRecord = {
            "step_id": script_intake.require_str(step_obj, "step_id", label=f"evidence.steps[{index}]"),
            "command": script_intake.require_str(step_obj, "command", label=f"evidence.steps[{index}]"),
            "result": script_intake.require_str(step_obj, "result", label=f"evidence.steps[{index}]"),
            "reply_count": script_intake.require_int(
                step_obj, "reply_count", label=f"evidence.steps[{index}]"
            ),
            "duration_ms": script_intake.require_int(
                step_obj, "duration_ms", label=f"evidence.steps[{index}]"
            ),
            "detail": script_intake.require_str(step_obj, "detail", label=f"evidence.steps[{index}]"),
        }
        if script_intake.has_field(step_obj, "violations"):
            raw_violations = script_intake.require_list(
                step_obj, "violations", label=f"evidence.steps[{index}]"
            )
            violations: list[str] = []
            for code in raw_violations:
                if not isinstance(code, str):
                    raise AssertionError("evidence violation code must be a string")
                violations.append(code)
            step["violations"] = violations
        steps.append(step)

    unverified_raw = script_intake.require_list(root, "unverified", label="evidence")
    unverified: list[str] = []
    for item in unverified_raw:
        if not isinstance(item, str):
            raise AssertionError("evidence unverified entry must be a string")
        unverified.append(item)

    evidence: replay.ReplayEvidenceRecord = {
        "schema": script_intake.require_str(root, "schema", label="evidence"),
        "mode": script_intake.require_str(root, "mode", label="evidence"),
        "mock": script_intake.require_bool(root, "mock", label="evidence"),
        "build_sha": script_intake.require_str(root, "build_sha", label="evidence"),
        "guild_scope": script_intake.require_str(root, "guild_scope", label="evidence"),
        "actor_role": script_intake.require_str(root, "actor_role", label="evidence"),
        "verdict": script_intake.require_str(root, "verdict", label="evidence"),
        "steps": steps,
        "total_duration_ms": script_intake.require_int(root, "total_duration_ms", label="evidence"),
        "unverified": unverified,
    }
    refusal = script_intake.optional_str(root, "refusal", label="evidence")
    if refusal is not None:
        evidence["refusal"] = refusal
    return evidence


class HelpJourneyReplayTests(unittest.TestCase):
    dir: Path
    evidence_path: Path
    base_transcript: MutableJsonObject
    base_map: MutableJsonObject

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
        self.base_transcript = _obj(
            _to_mutable(
                script_intake.parse_json(
                    replay.DEFAULT_TRANSCRIPT_PATH.read_text(encoding="utf-8")
                )
            )
        )
        self.base_map = _obj(
            _to_mutable(
                script_intake.parse_json(replay.DEFAULT_MAP_PATH.read_text(encoding="utf-8"))
            )
        )

    def _actor(self, data: MutableJsonObject) -> MutableJsonObject:
        return _obj(data["actor"])

    def _step(self, data: MutableJsonObject, index: int) -> MutableJsonObject:
        return _obj(_lst(data["steps"])[index])

    def _reply(
        self, data: MutableJsonObject, step_index: int, reply_index: int = 0
    ) -> MutableJsonObject:
        return _obj(_lst(self._step(data, step_index)["replies"])[reply_index])

    def _help_embed(self, data: MutableJsonObject) -> MutableJsonObject:
        return _obj(_lst(self._reply(data, 0)["embeds"])[0])

    def _help_field(self, data: MutableJsonObject, index: int = 0) -> MutableJsonObject:
        return _obj(_lst(self._help_embed(data)["fields"])[index])

    def _step_violations(self, evidence: replay.ReplayEvidenceRecord, index: int) -> list[str]:
        return evidence["steps"][index].get("violations", [])

    def write_json(self, name: str, payload: object) -> Path:
        path = self.dir / name
        path.write_text(json.dumps(payload), encoding="utf-8")
        return path

    def assert_embed_smoke_accepts(self, payload_path: Path) -> None:
        proc = subprocess.run(
            [
                sys.executable,
                "-B",
                "-c",
                (
                    "import sys; "
                    "sys.path.insert(0, sys.argv[1]); "
                    "import staging_help_embed_smoke as s; "
                    "s.load_payloads(sys.argv[2])"
                ),
                str(ROOT / "scripts"),
                str(payload_path),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(0, proc.returncode, proc.stderr)

    def run_cli(
        self,
        transcript: object | None = None,
        *,
        raw_text: str | None = None,
        rust_payloads: Path | None = None,
        map_path: Path | None = None,
    ) -> tuple[int, str, replay.ReplayEvidenceRecord]:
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
        evidence = _parse_evidence(self.evidence_path.read_text(encoding="utf-8"))
        return code, out.getvalue(), evidence

    def valid_rust_bundle(self) -> MutableJsonObject:
        expected: MutableJsonObject = {}
        embeds: MutableJsonObject = {}
        for key, (color, surface, has_icon, description) in RUST_ROW_CONTRACTS.items():
            text = f"{EXPECTED_FOOTER_BASE} · {surface}"
            icon: str | None = EXPECTED_ICON_URL if has_icon else None
            expected[key] = {"color": color, "footer_text": text, "icon_url": icon}
            footer: MutableJsonObject = {"text": text}
            if has_icon:
                footer["icon_url"] = EXPECTED_ICON_URL
            embeds[key] = {
                "type": "rich",
                "description": description,
                "color": color,
                "footer": footer,
            }
        for key in ("help", "help_topic"):
            _obj(embeds[key])["title"] = "Together We Own help"
        help_embed = _obj(embeds["help"])
        help_embed["description"] = (
            "**Server commands** (100 live)\n"
            "This is the last confirmed command list. Your picker hides gated commands you cannot use.\n\n"
            "**Check your progress** · Run `/rank` to see your XP, level, and server rank."
        )
        help_embed["fields"] = [
            {"name": "Leveling", "value": "/rank · /leaderboard"},
        ]
        return {"schema": embed_smoke.SCHEMA, "expected": expected, "embeds": embeds}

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
        self._reply(data, 1)["content"] = (
            "**Bot Helper**\n"
            "Level **5** · Rank **#1** of **1**\n"
            "XP **1,500** · 350/475 this level · **125** to level 6"
        )
        code, _, evidence = self.run_cli(data)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

    def test_multipage_help_footer_is_accepted(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        _obj(self._help_embed(data)["footer"])["text"] = "Together We Own · Help · Page 1 of 3"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

    def test_negative_elevated_actor_permissions_only_fails(self) -> None:
        for bits in (8, 32):
            with self.subTest(permissions_bitmask=bits):
                data = copy.deepcopy(self.base_transcript)
                self._actor(data)["permissions_bitmask"] = bits
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.ACTOR_MISMATCH.value,
                    self._step_violations(evidence, 0),
                )
                self.assertIn(
                    replay.ViolationCode.ACTOR_MISMATCH.value,
                    self._step_violations(evidence, 1),
                )

    def test_negative_wrong_actor_role_fails_without_echoing_transcript_role(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        self._actor(data)["role"] = "moderator"
        code, out, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertEqual("member", evidence["actor_role"])
        self.assertNotIn("moderator", out)
        self.assertNotIn("moderator", json.dumps(evidence))
        self.assertIn(
            replay.ViolationCode.ACTOR_MISMATCH.value,
            self._step_violations(evidence, 1),
        )

    def test_negative_staff_command_with_admin_permissions_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        self._actor(data)["permissions_bitmask"] = 8
        self._step(data, 1)["command"] = "ban"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.ACTOR_MISMATCH.value,
            self._step_violations(evidence, 1),
        )
        self.assertIn(
            replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE.value,
            self._step_violations(evidence, 1),
        )
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            self._step_violations(evidence, 1),
        )

    def test_negative_wrong_listed_followup_command_only_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        self._step(data, 1)["command"] = "leaderboard"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            self._step_violations(evidence, 1),
        )

    def test_negative_wrong_mapped_step_ids_fail_without_echoing_transcript_ids(self) -> None:
        for index, bad_id in ((0, "wrong_help_step"), (1, "wrong_followup_step")):
            with self.subTest(index=index):
                data = copy.deepcopy(self.base_transcript)
                self._step(data, index)["step_id"] = bad_id
                code, out, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
                    self._step_violations(evidence, index),
                )
                self.assertNotIn(bad_id, out)
                self.assertNotIn(bad_id, json.dumps(evidence))

    def test_negative_missing_response_on_help_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        self._step(data, 0)["replies"] = []
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertEqual(0, evidence["steps"][0]["reply_count"])
        self.assertIn(
            replay.ViolationCode.MISSING_RESPONSE.value,
            self._step_violations(evidence, 0),
        )

    def test_negative_missing_response_on_followup_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        self._step(data, 1)["replies"] = []
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertEqual(0, evidence["steps"][1]["reply_count"])
        self.assertIn(
            replay.ViolationCode.MISSING_RESPONSE.value,
            self._step_violations(evidence, 1),
        )

    def test_negative_duplicate_response_on_help_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        first = self._reply(data, 0)
        self._step(data, 0)["replies"] = [first, copy.deepcopy(first)]
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertEqual(2, evidence["steps"][0]["reply_count"])
        self.assertIn(
            replay.ViolationCode.DUPLICATE_RESPONSE.value,
            self._step_violations(evidence, 0),
        )

    def test_negative_duplicate_response_on_followup_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        first = self._reply(data, 1)
        self._step(data, 1)["replies"] = [first, copy.deepcopy(first)]
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertEqual(2, evidence["steps"][1]["reply_count"])
        self.assertIn(
            replay.ViolationCode.DUPLICATE_RESPONSE.value,
            self._step_violations(evidence, 1),
        )

    def test_negative_admin_only_commands_unavailable_to_member_fail(self) -> None:
        for command in ("ban", "command", "welcome-preview", "attendance"):
            with self.subTest(command=command):
                data = copy.deepcopy(self.base_transcript)
                self._step(data, 1)["command"] = command
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE.value,
                    self._step_violations(evidence, 1),
                )

    def test_negative_unpublished_or_unmapped_commands_fail(self) -> None:
        for command in ("templateassistant", "nonexistent-command"):
            with self.subTest(command=command):
                data = copy.deepcopy(self.base_transcript)
                self._step(data, 1)["command"] = command
                code, out, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.COMMAND_NOT_PUBLISHED.value,
                    self._step_violations(evidence, 1),
                )
                if command == "nonexistent-command":
                    self.assertNotIn(command, out)
                    self.assertNotIn(command, json.dumps(evidence))

    def test_negative_followup_not_listed_in_help_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        self._help_field(data)["value"] = "/leaderboard"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.FOLLOWUP_NOT_LISTED_IN_HELP.value,
            self._step_violations(evidence, 1),
        )

    def test_negative_help_listing_unavailable_or_unpublished_command_fails(self) -> None:
        cases = (
            ("admin command", "/rank · /ban", replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE),
            ("colon admin command", "/rank · Tip:/ban", replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE),
            ("double-slash admin command", "/rank · //ban", replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE),
            ("pseudo-scheme admin command", "/rank · Next://ban", replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE),
            (
                "url-adjacent admin command",
                "/rank · https://example.invalid/ok·/ban",
                replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE,
            ),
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
                self._help_field(data)["value"] = field_value
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(expected_code.value, self._step_violations(evidence, 0))

    def test_negative_help_trailing_hyphen_and_malformed_tokens_fail(self) -> None:
        replacing_cases = (
            ("trailing hyphen", "/rank- · /leaderboard"),
            ("control hyphen suffix", "/rank-2 · /leaderboard"),
            ("leading hyphen", "/-rank · /leaderboard"),
            ("trailing underscore", "/rank_ · /leaderboard"),
            ("escaped underscore", "/rank\\_foo · /leaderboard"),
            ("joined slash", "/rank/ban · /leaderboard"),
            ("double slash replacing followup", "//rank · /leaderboard"),
        )
        for label, field_value in replacing_cases:
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                self._help_field(data)["value"] = field_value
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.COMMAND_NOT_PUBLISHED.value,
                    self._step_violations(evidence, 0),
                )
                self.assertIn(
                    replay.ViolationCode.FOLLOWUP_NOT_LISTED_IN_HELP.value,
                    self._step_violations(evidence, 1),
                )

        italic_followup = copy.deepcopy(self.base_transcript)
        self._help_field(italic_followup)["value"] = "_/rank_ · /leaderboard"
        code, _, evidence = self.run_cli(italic_followup)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.FOLLOWUP_NOT_LISTED_IN_HELP.value,
            self._step_violations(evidence, 1),
        )

        alongside = copy.deepcopy(self.base_transcript)
        self._help_field(alongside)["value"] = "/rank · /rank-"
        code, _, evidence = self.run_cli(alongside)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.COMMAND_NOT_PUBLISHED.value,
            self._step_violations(evidence, 0),
        )

        gated_bad = copy.deepcopy(self.base_transcript)
        self._help_field(gated_bad, 4)["value"] = "Needs Manage Server\n/welcome-preview-"
        code, _, evidence = self.run_cli(gated_bad)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.COMMAND_NOT_PUBLISHED.value,
            self._step_violations(evidence, 0),
        )

        fake_needs = copy.deepcopy(self.base_transcript)
        _lst(self._help_embed(fake_needs)["fields"]).append(
            {"name": "Open", "value": "Needs no special permissions\n/ban", "inline": False}
        )
        code, _, evidence = self.run_cli(fake_needs)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE.value,
            self._step_violations(evidence, 0),
        )

        mismatched_needs = copy.deepcopy(self.base_transcript)
        _lst(self._help_embed(mismatched_needs)["fields"]).append(
            {"name": "Wrong gate", "value": "Needs Manage Server\n/ban", "inline": False}
        )
        code, _, evidence = self.run_cli(mismatched_needs)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            self._step_violations(evidence, 0),
        )

        valid_needs = copy.deepcopy(self.base_transcript)
        _lst(self._help_embed(valid_needs)["fields"]).append(
            {"name": "Bans", "value": "Needs Ban Members\n/ban", "inline": False}
        )
        code, _, evidence = self.run_cli(valid_needs)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

        for label, rsvp_value in (
            (
                "rsvp full notes",
                "/rsvp · /rsvp-attendance\n"
                "Paste the event id or link, e.g. https://discord.com/events/<server-id>/<event-id>.\n"
                "Totals include your saved response and saved time; live event availability is not checked.",
            ),
            (
                "rsvp url note only",
                "/rsvp · /rsvp-attendance\n"
                "Paste the event id or link, e.g. https://discord.com/events/<server-id>/<event-id>.",
            ),
        ):
            with self.subTest(case=label):
                url_note = copy.deepcopy(self.base_transcript)
                _lst(self._help_embed(url_note)["fields"]).append(
                    {"name": "RSVPs", "value": rsvp_value, "inline": False}
                )
                code, _, evidence = self.run_cli(url_note)
                self.assertEqual(0, code)
                self.assertEqual("PASS", evidence["verdict"])

        rsvp_note_on_leveling = copy.deepcopy(self.base_transcript)
        self._help_field(rsvp_note_on_leveling)["value"] = (
            "/rank · /leaderboard\n"
            "Paste the event id or link, e.g. https://discord.com/events/<server-id>/<event-id>."
        )
        code, _, evidence = self.run_cli(rsvp_note_on_leveling)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            self._step_violations(evidence, 0),
        )
        self.assertIn(
            replay.ViolationCode.FOLLOWUP_NOT_LISTED_IN_HELP.value,
            self._step_violations(evidence, 1),
        )

    def test_negative_non_canonical_staff_headers_and_closed_grammar_violations_fail(self) -> None:
        staff_gated_leveling_cases = (
            ("colon header", "Needs Manage Server:\n/rank · /leaderboard"),
            ("trailing space header", "Needs Manage Server \n/rank · /leaderboard"),
            ("crlf header", "Needs Manage Server\r\n/rank · /leaderboard"),
            ("needs administrator", "Needs Administrator\n/rank · /leaderboard"),
            ("inline staff note", "Needs Manage Server to use /rank"),
            ("bold header", "**Needs Manage Server**\n/rank · /leaderboard"),
            ("canonical header on ungated group", "Needs Manage Server\n/rank · /leaderboard"),
            ("owner trailing line", "/rank · /leaderboard\nOnly server owners may run these."),
            ("zero-width slash command", "/rank · /\u200bban"),
        )
        for label, field_value in staff_gated_leveling_cases:
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                self._help_field(data)["value"] = field_value
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
                    self._step_violations(evidence, 0),
                )
                self.assertIn(
                    replay.ViolationCode.FOLLOWUP_NOT_LISTED_IN_HELP.value,
                    self._step_violations(evidence, 1),
                )

        owner_field_name = copy.deepcopy(self.base_transcript)
        self._help_field(owner_field_name)["name"] = "Owner commands"
        code, _, evidence = self.run_cli(owner_field_name)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            self._step_violations(evidence, 0),
        )
        self.assertIn(
            replay.ViolationCode.FOLLOWUP_NOT_LISTED_IN_HELP.value,
            self._step_violations(evidence, 1),
        )

        for label, gated_value in (
            ("gated colon header", "Needs Manage Server:\n/welcome-preview"),
            ("gated crlf header", "Needs Manage Server\r\n/welcome-preview"),
            ("gated trailing line", "Needs Manage Server\n/welcome-preview\nStaff only."),
            ("gated wrong group command", "Needs Manage Server\n/game-mix"),
        ):
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                self._help_field(data, 4)["value"] = gated_value
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
                    self._step_violations(evidence, 0),
                )

        extra_field_cases: tuple[tuple[str, MutableJsonObject], ...] = (
            ("unknown extra field", {"name": "Owner commands", "value": "Staff only", "inline": False}),
            ("duplicate group field", {"name": "Leveling", "value": "/rank", "inline": False}),
            ("builtin in custom", {"name": "Custom", "value": "/rank", "inline": False}),
            (
                "rsvp bogus trailing line",
                {
                    "name": "RSVPs",
                    "value": "/rsvp · /rsvp-attendance\nOnly server owners may run these.",
                    "inline": False,
                },
            ),
            (
                "rsvp note without anchor",
                {
                    "name": "RSVPs",
                    "value": "/rsvp\nPaste the event id or link, e.g. https://discord.com/events/<server-id>/<event-id>.",
                    "inline": False,
                },
            ),
        )
        for label, extra_field in extra_field_cases:
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                _lst(self._help_embed(data)["fields"]).append(extra_field)
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
                    self._step_violations(evidence, 0),
                )

        extra_provider = copy.deepcopy(self.base_transcript)
        self._help_embed(extra_provider)["provider"] = {
            "name": "Only server owners may run /rank"
        }
        code, _, evidence = self.run_cli(extra_provider)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            self._step_violations(evidence, 0),
        )

        extra_content = copy.deepcopy(self.base_transcript)
        reply = self._reply(extra_content, 0)
        existing_content = reply["content"]
        self.assertIsInstance(existing_content, str)
        if isinstance(existing_content, str):
            reply["content"] = existing_content + "\nOnly server owners can run `/rank`."
        code, _, evidence = self.run_cli(extra_content)
        self.assertEqual(1, code)
        self.assertEqual("FAIL", evidence["verdict"])
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            self._step_violations(evidence, 0),
        )

    def test_negative_help_description_instructions_unavailable_or_unpublished_fail(self) -> None:
        cases = (
            (
                "admin command in description",
                "\n**Moderation** · Run `/ban`.",
                replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE,
            ),
            (
                "italic admin command in description",
                "\nRun _/ban_.",
                replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE,
            ),
            (
                "double-underscore admin command in description",
                "\nRun __/ban__.",
                replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE,
            ),
            (
                "italic ghost command in description",
                "\nRun _/ghost-cmd_.",
                replay.ViolationCode.COMMAND_NOT_PUBLISHED,
            ),
            (
                "italic unpublished command in description",
                "\nRun _/templateassistant_.",
                replay.ViolationCode.COMMAND_NOT_PUBLISHED,
            ),
            (
                "pseudo-scheme admin command in description",
                "\nNext://ban",
                replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE,
            ),
            (
                "ghost command in description",
                "\n**Moderation** · Run `/ghost-cmd`.",
                replay.ViolationCode.COMMAND_NOT_PUBLISHED,
            ),
            (
                "unpublished command in description",
                "\n**Moderation** · Run `/templateassistant`.",
                replay.ViolationCode.COMMAND_NOT_PUBLISHED,
            ),
            (
                "trailing hyphen in description",
                "\n**Progress** · Run `/rank-`.",
                replay.ViolationCode.COMMAND_NOT_PUBLISHED,
            ),
            (
                "owner restriction note in description",
                "\nOnly server owners can run `/rank`.",
                replay.ViolationCode.REPLY_SHAPE_MISMATCH,
            ),
            (
                "zero-width slash ban in description",
                "\nRun /\u200bban.",
                replay.ViolationCode.REPLY_SHAPE_MISMATCH,
            ),
            (
                "arbitrary uncanonical member line in description",
                "\n**Check standings** · Run `/leaderboard`.",
                replay.ViolationCode.REPLY_SHAPE_MISMATCH,
            ),
        )
        for label, extra_line, expected_code in cases:
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                embed = self._help_embed(data)
                existing_desc = embed["description"]
                self.assertIsInstance(existing_desc, str)
                if isinstance(existing_desc, str):
                    embed["description"] = existing_desc + extra_line
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(expected_code.value, self._step_violations(evidence, 0))

        for label, bad_name, expected_code in (
            ("backticked admin in field name", "Run `/ban`.", replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE),
            ("italic admin in field name", "Run _/ban_.", replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE),
            ("ghost in field name", "Run `/ghost-cmd`.", replay.ViolationCode.COMMAND_NOT_PUBLISHED),
        ):
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                self._help_field(data)["name"] = bad_name
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(expected_code.value, self._step_violations(evidence, 0))

        for label, extra_content, expected_code in (
            ("backticked admin in help reply content", "\nRun `/ban`.", replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE),
            ("italic admin in help reply content", "\nRun _/ban_.", replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE),
            ("pseudo-scheme admin in help reply content", "\nNext://ban", replay.ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE),
            ("ghost in help reply content", "\nRun `/ghost-cmd`.", replay.ViolationCode.COMMAND_NOT_PUBLISHED),
        ):
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                reply = self._reply(data, 0)
                existing_content = reply["content"]
                self.assertIsInstance(existing_content, str)
                if isinstance(existing_content, str):
                    reply["content"] = existing_content + extra_content
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(expected_code.value, self._step_violations(evidence, 0))

        canonical_live_count = copy.deepcopy(self.base_transcript)
        embed = self._help_embed(canonical_live_count)
        existing_desc = embed["description"]
        self.assertIsInstance(existing_desc, str)
        if isinstance(existing_desc, str):
            embed["description"] = existing_desc.replace("(7 live)", "(46 live)", 1)
        code, _, evidence = self.run_cli(canonical_live_count)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

    def test_rank_accepts_rendered_member_results(self) -> None:
        for content in (
            "**New Member**\nLevel **0** · Rank **Unranked** (no XP recorded)\n"
            "XP **0** · 0/100 this level · **100** to level 1",
            "**Zero XP**\nLevel **0** · Rank **#2** of **3**\n"
            "XP **0** · 0/100 this level · **100** to level 1",
            "**Test\\_Member**\nLevel **20** · Rank **#2** of **1500**\n"
            "XP **24,950** · 1,100/3,100 this level · **2,000** to level 21",
        ):
            with self.subTest(content=content):
                data = copy.deepcopy(self.base_transcript)
                self._reply(data, 1)["content"] = content
                code, _, evidence = self.run_cli(data)
                self.assertEqual(0, code)
                self.assertEqual("PASS", evidence["verdict"])

    def test_rank_requires_one_complete_consistent_result(self) -> None:
        ranked = (
            "**Member**\nLevel **5** · Rank **#1** of **1**\n"
            "XP **1,500** · 350/475 this level · **125** to level 6"
        )
        missing_values = (
            ranked[:match.start()] + ranked[match.end():]
            for match in re.finditer(r"[0-9,]+", ranked)
        )
        for content in (
            "Level **unavailable** · Rank **unavailable** · XP **unavailable** · Unable to level up",
            *missing_values,
            ranked.partition("\n")[2],
            ranked + "\n",
            ranked.replace("**#1** of **1**", "**Unranked** (no XP recorded)"),
            ranked.replace("#1", "#2"),
            ranked.replace("1,500", "1500"),
            ranked.replace("125", "126"),
        ):
            with self.subTest(content=content):
                data = copy.deepcopy(self.base_transcript)
                self._reply(data, 1)["content"] = content
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
                    self._step_violations(evidence, 1),
                )

    def test_negative_wrong_rank_result_and_reply_envelope_fail(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        self._reply(data, 1)["content"] = "Unexpected non-rank reply"
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            self._step_violations(evidence, 1),
        )

        non_ephemeral = copy.deepcopy(self.base_transcript)
        self._reply(non_ephemeral, 0)["ephemeral"] = False
        code, _, evidence = self.run_cli(non_ephemeral)
        self.assertEqual(1, code)
        self.assertIn(
            replay.ViolationCode.REPLY_SHAPE_MISMATCH.value,
            self._step_violations(evidence, 0),
        )

    def test_negative_targeted_allowed_mentions_fail(self) -> None:
        cases: dict[str, MutableJsonObject] = {
            "parse users": {"parse": ["users"]},
            "explicit users": {"parse": [], "users": ["1555111222333444555"]},
            "explicit roles": {"parse": [], "roles": ["1555111222333444556"]},
            "replied user": {"parse": [], "replied_user": True},
        }
        for label, mentions in cases.items():
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                self._reply(data, 1)["allowed_mentions"] = mentions
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertIn(
                    replay.ViolationCode.FORBIDDEN_OUTPUT.value,
                    self._step_violations(evidence, 1),
                )

    def test_negative_help_brand_mismatch_fails(self) -> None:
        def wrong_color(embed: MutableJsonObject) -> None:
            embed["color"] = 0x123456

        def wrong_icon(embed: MutableJsonObject) -> None:
            _obj(embed["footer"])["icon_url"] = "https://example.invalid/wrong.png"

        def invalid_page_footer(embed: MutableJsonObject) -> None:
            _obj(embed["footer"])["text"] = "Together We Own · Help · Page 2 of 2"

        def unexpected_author(embed: MutableJsonObject) -> None:
            embed["author"] = {"name": "unexpected"}

        mutations: dict[str, Callable[[MutableJsonObject], None]] = {
            "wrong color": wrong_color,
            "wrong icon url": wrong_icon,
            "invalid page footer": invalid_page_footer,
            "unexpected author": unexpected_author,
        }
        for label, mutate in mutations.items():
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                mutate(self._help_embed(data))
                code, _, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertIn(
                    replay.ViolationCode.HELP_BRAND_MISMATCH.value,
                    self._step_violations(evidence, 0),
                )

    def test_negative_empty_reply_fails(self) -> None:
        data = copy.deepcopy(self.base_transcript)
        self._reply(data, 1)["content"] = "   \n  "
        code, _, evidence = self.run_cli(data)
        self.assertEqual(1, code)
        self.assertIn(
            replay.ViolationCode.EMPTY_RESPONSE.value,
            self._step_violations(evidence, 1),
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
                reply = self._reply(data, 1)
                existing_content = reply["content"]
                self.assertIsInstance(existing_content, str)
                if isinstance(existing_content, str):
                    reply["content"] = existing_content + "\n" + bad_text
                code, out, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertIn(
                    replay.ViolationCode.FORBIDDEN_OUTPUT.value,
                    self._step_violations(evidence, 1),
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
                self._help_field(data)["value"] = field_value
                code, out, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertEqual("FAIL", evidence["verdict"])
                self.assertIn(
                    replay.ViolationCode.FORBIDDEN_OUTPUT.value,
                    self._step_violations(evidence, 0),
                )
                self.assertNotIn("1555111222333444555", out)
                self.assertNotIn("1555111222333444555", json.dumps(evidence))

    def test_negative_forbidden_text_in_embed_metadata_is_detected(self) -> None:
        blocked_sentinel = "RAW_SECRET_SENTINEL_never_echo_42"

        def set_url(embed: MutableJsonObject) -> None:
            embed["url"] = f"https://example.invalid/{blocked_sentinel}"

        def set_author(embed: MutableJsonObject) -> None:
            embed["author"] = {"name": blocked_sentinel}

        def set_image(embed: MutableJsonObject) -> None:
            embed["image"] = {"url": f"https://example.invalid/{blocked_sentinel}.png"}

        def set_provider(embed: MutableJsonObject) -> None:
            embed["provider"] = {"name": blocked_sentinel}

        mutations: dict[str, Callable[[MutableJsonObject], None]] = {
            "embed url": set_url,
            "embed author": set_author,
            "embed image": set_image,
            "embed provider": set_provider,
        }
        for label, mutate in mutations.items():
            with self.subTest(case=label):
                data = copy.deepcopy(self.base_transcript)
                mutate(self._help_embed(data))
                code, out, evidence = self.run_cli(data)
                self.assertEqual(1, code)
                self.assertIn(
                    replay.ViolationCode.FORBIDDEN_OUTPUT.value,
                    self._step_violations(evidence, 0),
                )
                self.assertNotIn(blocked_sentinel, out)
                self.assertNotIn(blocked_sentinel, json.dumps(evidence))

    def test_fences_refuse_live_guild_snowflakes_control_chars_and_invalid_inputs(self) -> None:
        member_snowflake = "123456789012345678"
        prefix_sentinel = "gh" + "p_SyntheticPayloadNeverEcho42"

        def set_top(key: str, value: MutableJson) -> Callable[[MutableJsonObject], None]:
            def mutate(d: MutableJsonObject) -> None:
                d[key] = value

            return mutate

        def set_actor(key: str, value: MutableJson) -> Callable[[MutableJsonObject], None]:
            def mutate(d: MutableJsonObject) -> None:
                self._actor(d)[key] = value

            return mutate

        def set_step(
            index: int, key: str, value: MutableJson
        ) -> Callable[[MutableJsonObject], None]:
            def mutate(d: MutableJsonObject) -> None:
                self._step(d, index)[key] = value

            return mutate

        cases: dict[str, Callable[[MutableJsonObject], None]] = {
            "live guild": set_top("guild_id", fenced.LIVE_GUILD_ID),
            "other guild": set_top("guild_id", "9999999999999999999"),
            "wrong app": set_top("application_id", "1111111111111111111"),
            "bad sha": set_top("build_sha", "not-a-sha"),
            "non-offline mode": set_top("mode", "live-staging"),
            "numeric member id alias": set_actor("alias", member_snowflake),
            "embedded snowflake alias": set_actor("alias", f"member-{member_snowflake}"),
            "snowflake role": set_actor("role", member_snowflake),
            "snowflake step_id": set_step(0, "step_id", member_snowflake),
            "newline in step_id": set_step(0, "step_id", "invoke_help\nVERDICT PASS"),
            "ansi control in command": set_step(1, "command", "rank\x1b[31m"),
            "sentinel in step_id": set_step(0, "step_id", prefix_sentinel),
            "sentinel in command": set_step(1, "command", prefix_sentinel),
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
        def drop_forbidden(m: MutableJsonObject) -> None:
            m.pop("forbidden_output")

        def drop_actor(m: MutableJsonObject) -> None:
            m.pop("actor")

        def bad_brand_color(m: MutableJsonObject) -> None:
            _obj(_obj(self._step(m, 0)["expected_reply"])["embed_brand"])["color"] = "orange"

        def drop_rank_strings(m: MutableJsonObject) -> None:
            _obj(self._step(m, 1)["expected_reply"]).pop("required_content_substrings")

        def mismatch_followup(m: MutableJsonObject) -> None:
            _obj(self._step(m, 0)["expected_reply"])["lists_followup_command"] = "leaderboard"

        cases: dict[str, Callable[[MutableJsonObject], None]] = {
            "missing forbidden_output": drop_forbidden,
            "missing actor": drop_actor,
            "bad brand color": bad_brand_color,
            "missing rank required strings": drop_rank_strings,
            "mismatched followup command": mismatch_followup,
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

        dup_raw = valid_raw.replace(
            '"schema_version": 1', '"schema_version": 1, "schema_version": 1', 1
        )
        self.assertNotEqual(valid_raw, dup_raw)
        restored_raw = dup_raw.replace(
            '"schema_version": 1, "schema_version": 1', '"schema_version": 1', 1
        )
        self.assertEqual(self.base_transcript, _to_mutable(script_intake.parse_json(restored_raw)))
        with self.assertRaisesRegex(ValueError, "duplicate JSON object key"):
            script_intake.parse_json(dup_raw)

        code, out, evidence = self.run_cli(raw_text=dup_raw)
        self.assertEqual(2, code)
        self.assertIn("REFUSED", out)
        self.assertEqual("REFUSED", evidence["verdict"])
        self.assertIn("not valid bounded JSON", evidence.get("refusal", ""))

    def test_rust_payload_bundle_cross_check(self) -> None:
        bundle = self.valid_rust_bundle()
        good_path = self.write_json("rust-payloads-good.json", bundle)
        code, _, evidence = self.run_cli(rust_payloads=good_path)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

        bad_color = copy.deepcopy(bundle)
        _obj(_obj(bad_color["expected"])["help"])["color"] = 0x000001
        _obj(_obj(bad_color["embeds"])["help"])["color"] = 0x000001
        bad_color_path = self.write_json("rust-payloads-bad-color.json", bad_color)
        self.assert_embed_smoke_accepts(bad_color_path)
        code, _, evidence = self.run_cli(rust_payloads=bad_color_path)
        self.assertEqual(2, code)
        self.assertEqual("REFUSED", evidence["verdict"])
        self.assertIn("brand expectations disagree with journey map", evidence.get("refusal", ""))

        bad_title = copy.deepcopy(bundle)
        _obj(_obj(bad_title["embeds"])["help"])["title"] = "Changed title"
        bad_title_path = self.write_json("rust-payloads-bad-title.json", bad_title)
        self.assert_embed_smoke_accepts(bad_title_path)
        code, _, evidence = self.run_cli(rust_payloads=bad_title_path)
        self.assertEqual(2, code)
        self.assertEqual("REFUSED", evidence["verdict"])
        self.assertIn("help title disagrees with journey map", evidence.get("refusal", ""))

        bad_desc = copy.deepcopy(bundle)
        _obj(_obj(bad_desc["embeds"])["help"])["description"] = "Unrelated description"
        bad_desc_path = self.write_json("rust-payloads-bad-desc.json", bad_desc)
        self.assert_embed_smoke_accepts(bad_desc_path)
        code, _, evidence = self.run_cli(rust_payloads=bad_desc_path)
        self.assertEqual(2, code)
        self.assertEqual("REFUSED", evidence["verdict"])
        self.assertIn("help description disagrees with journey map", evidence.get("refusal", ""))

        bundle_cases = (
            ("admin command", "/rank · /ban", "command unavailable to mapped member"),
            ("ghost command", "/rank · /ghost-cmd", "unpublished or unmapped command"),
            ("unpublished command", "/rank · /templateassistant", "unpublished or unmapped command"),
            (
                "trailing hyphen replacing followup",
                "/rank- · /leaderboard",
                "unpublished or unmapped command",
            ),
            (
                "trailing hyphen alongside followup",
                "/rank · /rank-",
                "unpublished or unmapped command",
            ),
            (
                "control hyphen suffix",
                "/rank-2 · /leaderboard",
                "unpublished or unmapped command",
            ),
            (
                "escaped underscore command",
                "/rank · /rank\\_foo",
                "unpublished or unmapped command",
            ),
            (
                "double slash replacing followup",
                "//rank · /leaderboard",
                "unpublished or unmapped command",
            ),
            (
                "pseudo-scheme admin command",
                "/rank · Next://ban",
                "unpublished or unmapped command",
            ),
            ("mass mention", "/rank · @everyone", "contains forbidden output"),
            ("blocked sentinel", "/rank · RAW_SECRET_SENTINEL", "contains forbidden output"),
            ("member mention", "/rank · <@1555111222333444555>", "contains forbidden output"),
            (
                "staff colon header",
                "Needs Manage Server:\n/rank · /leaderboard",
                "does not list follow-up command",
            ),
            (
                "staff trailing space header",
                "Needs Manage Server \n/rank · /leaderboard",
                "does not list follow-up command",
            ),
            (
                "staff crlf header",
                "Needs Manage Server\r\n/rank · /leaderboard",
                "does not list follow-up command",
            ),
            (
                "staff administrator header",
                "Needs Administrator\n/rank · /leaderboard",
                "does not list follow-up command",
            ),
            (
                "staff inline note",
                "Needs Manage Server to use /rank",
                "does not list follow-up command",
            ),
            (
                "staff bold header",
                "**Needs Manage Server**\n/rank · /leaderboard",
                "does not list follow-up command",
            ),
            (
                "owner trailing line",
                "/rank · /leaderboard\nOnly server owners may run these.",
                "does not list follow-up command",
            ),
            (
                "zero-width slash ban",
                "/rank · /\u200bban",
                "does not list follow-up command",
            ),
        )
        for label, field_value, expected_refusal in bundle_cases:
            with self.subTest(case=label):
                bad_bundle = copy.deepcopy(bundle)
                _obj(_lst(_obj(_obj(bad_bundle["embeds"])["help"])["fields"])[0])[
                    "value"
                ] = field_value
                bad_path = self.write_json(
                    f"rust-payloads-bad-{label.replace(' ', '_')}.json", bad_bundle
                )
                self.assert_embed_smoke_accepts(bad_path)
                code, out, evidence = self.run_cli(rust_payloads=bad_path)
                self.assertEqual(2, code)
                self.assertEqual("REFUSED", evidence["verdict"])
                self.assertIn(expected_refusal, evidence.get("refusal", ""))
                self.assertNotIn("RAW_SECRET_SENTINEL", out)
                self.assertNotIn("RAW_SECRET_SENTINEL", json.dumps(evidence))
                self.assertNotIn("1555111222333444555", out)
                self.assertNotIn("1555111222333444555", json.dumps(evidence))

        desc_cases = (
            (
                "description admin command",
                "\n**Moderation** · Run `/ban`.",
                "command unavailable to mapped member",
            ),
            (
                "description italic admin command",
                "\nRun _/ban_.",
                "command unavailable to mapped member",
            ),
            (
                "description italic ghost command",
                "\nRun _/ghost-cmd_.",
                "unpublished or unmapped command",
            ),
            (
                "description italic unpublished command",
                "\nRun _/templateassistant_.",
                "unpublished or unmapped command",
            ),
            (
                "description pseudo-scheme admin",
                "\nNext://ban",
                "unpublished or unmapped command",
            ),
            (
                "description ghost command",
                "\n**Moderation** · Run `/ghost-cmd`.",
                "unpublished or unmapped command",
            ),
            (
                "description unpublished command",
                "\n**Moderation** · Run `/templateassistant`.",
                "unpublished or unmapped command",
            ),
            (
                "description trailing hyphen",
                "\n**Progress** · Run `/rank-`.",
                "unpublished or unmapped command",
            ),
            (
                "description owner restriction",
                "\nOnly server owners can run `/rank`.",
                "failed journey contract",
            ),
            (
                "description zero-width ban",
                "\nRun /\u200bban.",
                "failed journey contract",
            ),
        )
        for label, extra_line, expected_refusal in desc_cases:
            with self.subTest(case=label):
                bad_bundle = copy.deepcopy(bundle)
                help_embed = _obj(_obj(bad_bundle["embeds"])["help"])
                existing_desc = help_embed["description"]
                self.assertIsInstance(existing_desc, str)
                if isinstance(existing_desc, str):
                    help_embed["description"] = existing_desc + extra_line
                bad_path = self.write_json(
                    f"rust-payloads-bad-{label.replace(' ', '_')}.json", bad_bundle
                )
                self.assert_embed_smoke_accepts(bad_path)
                code, _, evidence = self.run_cli(rust_payloads=bad_path)
                self.assertEqual(2, code)
                self.assertEqual("REFUSED", evidence["verdict"])
                self.assertIn(expected_refusal, evidence.get("refusal", ""))

        for label, bad_name, expected_refusal in (
            ("field name backticked admin", "Run `/ban`.", "command unavailable to mapped member"),
            ("field name italic admin", "Run _/ban_.", "command unavailable to mapped member"),
            ("field name ghost", "Run `/ghost-cmd`.", "unpublished or unmapped command"),
            ("field name owner commands", "Owner commands", "does not list follow-up command"),
        ):
            with self.subTest(case=label):
                bad_bundle = copy.deepcopy(bundle)
                _obj(_lst(_obj(_obj(bad_bundle["embeds"])["help"])["fields"])[0])["name"] = bad_name
                bad_path = self.write_json(
                    f"rust-payloads-bad-{label.replace(' ', '_')}.json", bad_bundle
                )
                self.assert_embed_smoke_accepts(bad_path)
                code, _, evidence = self.run_cli(rust_payloads=bad_path)
                self.assertEqual(2, code)
                self.assertEqual("REFUSED", evidence["verdict"])
                self.assertIn(expected_refusal, evidence.get("refusal", ""))

        gated_cases = (
            ("gated ghost", "Needs Manage Server\n/ghost-cmd", "unpublished or unmapped command"),
            (
                "gated trailing hyphen",
                "Needs Manage Server\n/welcome-preview-",
                "unpublished or unmapped command",
            ),
            (
                "fake needs header",
                "Needs no special permissions\n/ban",
                "command unavailable to mapped member",
            ),
            (
                "mismatched needs header",
                "Needs Manage Server\n/ban",
                "failed journey contract",
            ),
        )
        for label, gated_value, expected_refusal in gated_cases:
            with self.subTest(case=label):
                gated_bad = copy.deepcopy(bundle)
                _lst(_obj(_obj(gated_bad["embeds"])["help"])["fields"]).append(
                    {"name": "Admin", "value": gated_value}
                )
                gated_bad_path = self.write_json(
                    f"rust-payloads-bad-{label.replace(' ', '_')}.json", gated_bad
                )
                self.assert_embed_smoke_accepts(gated_bad_path)
                code, _, evidence = self.run_cli(rust_payloads=gated_bad_path)
                self.assertEqual(2, code)
                self.assertEqual("REFUSED", evidence["verdict"])
                self.assertIn(expected_refusal, evidence.get("refusal", ""))

        valid_gated_bundle = copy.deepcopy(bundle)
        _lst(_obj(_obj(valid_gated_bundle["embeds"])["help"])["fields"]).append(
            {"name": "Bans", "value": "Needs Ban Members\n/ban"}
        )
        valid_gated_path = self.write_json("rust-payloads-good-gated.json", valid_gated_bundle)
        self.assert_embed_smoke_accepts(valid_gated_path)
        code, _, evidence = self.run_cli(rust_payloads=valid_gated_path)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

        url_bundle = copy.deepcopy(bundle)
        _lst(_obj(_obj(url_bundle["embeds"])["help"])["fields"]).append(
            {
                "name": "RSVPs",
                "value": (
                    "/rsvp · /rsvp-attendance\n"
                    "Paste the event id or link, e.g. https://discord.com/events/<server-id>/<event-id>.\n"
                    "Totals include your saved response and saved time; live event availability is not checked."
                ),
            }
        )
        url_bundle_path = self.write_json("rust-payloads-good-url-note.json", url_bundle)
        self.assert_embed_smoke_accepts(url_bundle_path)
        code, _, evidence = self.run_cli(rust_payloads=url_bundle_path)
        self.assertEqual(0, code)
        self.assertEqual("PASS", evidence["verdict"])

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
