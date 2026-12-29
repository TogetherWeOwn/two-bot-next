#!/usr/bin/env python3
"""Deterministic offline replay verifier for the TWO Bot member /help journey."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from enum import Enum
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = ROOT / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import check_run_record  # noqa: E402
import script_intake  # noqa: E402
import staging_automation_read_smoke as fenced  # noqa: E402
import staging_help_embed_smoke as embed_smoke  # noqa: E402

EVIDENCE_SCHEMA = "two_bot_help_journey_replay.v1"
DEFAULT_MAP_PATH = Path(__file__).resolve().parent / "journey-map.json"
DEFAULT_TRANSCRIPT_PATH = (
    Path(__file__).resolve().parent / "fixtures" / "member_help_journey.json"
)
INVENTORY_PATH = ROOT / "crates" / "core" / "tests" / "fixtures" / "smoke_surface_inventory.json"
PUBLISH_SET_PATH = (
    ROOT / "crates" / "core" / "tests" / "fixtures" / "staging_published_commands.json"
)
INPUT_CAP_BYTES = 1 << 20
SHA_RE = re.compile(r"[0-9a-f]{40}")
SAFE_IDENTIFIER_RE = re.compile(r"^[A-Za-z][A-Za-z0-9_-]{0,63}$")
SAFE_COMMAND_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,31}$")
SNOWFLAKE_SUBSTRING_RE = re.compile(r"(?<!\d)[0-9]{16,20}(?!\d)")
DISCORD_MENTION_RE = re.compile(r"<(?:@!?|@&|#)\d+>")
COMMAND_TOKEN_RE = re.compile(r"(?<![A-Za-z0-9_-])/([a-z0-9][a-z0-9_-]{0,31})\b")
PAGED_FOOTER_RE = re.compile(r"^Together We Own · Help · Page ([1-9][0-9]*) of ([1-9][0-9]*)$")
DISCORD_BOT_AUTH_RE = re.compile(
    r"(?:Authorization\s*:\s*Bot\s+\S+|\bBot\s+[A-Za-z0-9_-]{20,}(?:\.[A-Za-z0-9_-]+)*)",
    re.IGNORECASE,
)
DISCORD_DOTTED_TOKEN_RE = re.compile(
    r"\b[MN][A-Za-z0-9_-]{23,28}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,}\b"
)
ALLOWED_MENTIONS_KEYS = frozenset({"parse", "users", "roles", "replied_user"})
ADMIN_BIT = 8
MAX_HELP_PAGES = 128

UNVERIFIED_OFFLINE = (
    "Default replay validates the hand-written fixture in verification/help/fixtures/member_help_journey.json; runtime drift in real /help or /rank output is not detected unless a fresh Rust bundle is passed via --rust-payloads (which covers /help embeds only, not /rank).",
    "Live Discord gateway slash-interaction delivery for /help and /rank requires a real human member in TWO Staging.",
    "Live test-bot branded embed readback (scripts/staging_help_embed_smoke.py) requires operator staging bindings.",
    "Live staging health and command-registry readback (scripts/staging_smoke_run.py) requires staging Worker and bot bindings.",
    "All features outside /help page-1 discovery and follow-up /rank remain uncovered by this journey.",
)


class Refused(Exception):
    """Input or fence refusal before journey verification runs (exit 2)."""


class ViolationCode(str, Enum):
    ACTOR_MISMATCH = "ACTOR_MISMATCH"
    MISSING_RESPONSE = "MISSING_RESPONSE"
    DUPLICATE_RESPONSE = "DUPLICATE_RESPONSE"
    EMPTY_RESPONSE = "EMPTY_RESPONSE"
    COMMAND_NOT_PUBLISHED = "COMMAND_NOT_PUBLISHED"
    COMMAND_UNAVAILABLE_TO_ROLE = "COMMAND_UNAVAILABLE_TO_ROLE"
    FOLLOWUP_NOT_LISTED_IN_HELP = "FOLLOWUP_NOT_LISTED_IN_HELP"
    HELP_BRAND_MISMATCH = "HELP_BRAND_MISMATCH"
    REPLY_SHAPE_MISMATCH = "REPLY_SHAPE_MISMATCH"
    FORBIDDEN_OUTPUT = "FORBIDDEN_OUTPUT"


@dataclass(frozen=True)
class CommandSpec:
    name: str
    default_member_permissions: int | None
    published: bool


@dataclass(frozen=True)
class ActorProfile:
    alias: str
    role: str
    permissions_bitmask: int


@dataclass(frozen=True)
class RecordedReply:
    ephemeral: bool
    allowed_mentions_parse: tuple[str, ...]
    content: str
    embeds: tuple[dict[str, Any], ...]
    allowed_mentions_users: tuple[str, ...] = ()
    allowed_mentions_roles: tuple[str, ...] = ()
    allowed_mentions_replied_user: bool = False


@dataclass(frozen=True)
class StepTrace:
    step_id: str
    command: str
    replies: tuple[RecordedReply, ...]
    duration_ms: int


@dataclass(frozen=True)
class JourneyTranscript:
    schema_version: int
    mode: str
    build_sha: str
    guild_id: str
    application_id: str
    actor: ActorProfile
    steps: tuple[StepTrace, ...]


def _sanitize_log_text(value: str) -> str:
    return "".join(ch if 32 <= ord(ch) < 127 else f"\\x{ord(ch):02x}" for ch in value)


@dataclass(frozen=True)
class StepOutcome:
    step_id: str
    command: str
    result: str
    reply_count: int
    duration_ms: int
    violations: tuple[ViolationCode, ...]
    detail: str

    def line(self) -> str:
        safe_step = _sanitize_log_text(self.step_id)
        safe_cmd = _sanitize_log_text(self.command)
        safe_detail = _sanitize_log_text(self.detail)
        return f"{self.result.upper():7} {safe_step} (/{safe_cmd}): {safe_detail}"

    def record(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "step_id": self.step_id,
            "command": f"/{self.command}",
            "result": self.result,
            "reply_count": self.reply_count,
            "duration_ms": self.duration_ms,
            "detail": self.detail,
        }
        if self.violations:
            out["violations"] = [code.value for code in self.violations]
        return out


@dataclass(frozen=True)
class ReplayReport:
    mode: str
    mock: bool
    build_sha: str
    guild_scope: str
    actor_role: str
    verdict: str
    refusal: str | None
    steps: tuple[StepOutcome, ...]
    total_duration_ms: int
    unverified: tuple[str, ...] = UNVERIFIED_OFFLINE

    def exit_code(self) -> int:
        return {"PASS": 0, "FAIL": 1, "REFUSED": 2}[self.verdict]

    def evidence(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "schema": EVIDENCE_SCHEMA,
            "mode": self.mode,
            "mock": self.mock,
            "build_sha": self.build_sha,
            "guild_scope": self.guild_scope,
            "actor_role": self.actor_role,
            "verdict": self.verdict,
            "steps": [step.record() for step in self.steps],
            "total_duration_ms": self.total_duration_ms,
            "unverified": list(self.unverified),
        }
        if self.refusal is not None:
            out["refusal"] = self.refusal
        return out


def _has_control_chars(value: str) -> bool:
    return any(ord(ch) < 32 or ord(ch) == 127 for ch in value)


def _require_safe_identifier(value: Any, label: str, forbidden: list[str] | None = None) -> str:
    if not isinstance(value, str) or _has_control_chars(value):
        raise Refused(f"refusing: {label} contains invalid or control characters")
    if SNOWFLAKE_SUBSTRING_RE.search(value):
        raise Refused(f"refusing: {label} must not contain numeric snowflake IDs")
    if not SAFE_IDENTIFIER_RE.fullmatch(value):
        raise Refused(f"refusing: {label} must be a synthetic ASCII identifier")
    if _text_has_forbidden(value, forbidden or []):
        raise Refused(f"refusing: {label} failed public-safety scan")
    return value


def _require_string_list(value: Any, label: str, *, allow_empty: bool = False) -> list[str]:
    if not isinstance(value, list) or (not allow_empty and not value):
        raise Refused(f"refusing: {label} must be a non-empty list of strings")
    if any(not isinstance(item, str) or not item for item in value):
        raise Refused(f"refusing: {label} entries must be non-empty strings")
    return value


def _read_bounded_json(path: Path, label: str) -> Any:
    try:
        with path.open("rb") as handle:
            raw = script_intake.read_with_overflow(handle, INPUT_CAP_BYTES)
    except OSError:
        raise Refused(f"refusing: {label} unreadable") from None
    if len(raw) > INPUT_CAP_BYTES:
        raise Refused(f"refusing: {label} exceeds byte cap")
    try:
        return script_intake.decode_json(raw, max_depth=32)
    except (ValueError, UnicodeDecodeError, RecursionError):
        raise Refused(f"refusing: {label} is not valid bounded JSON") from None


def load_journey_map(path: Path = DEFAULT_MAP_PATH) -> dict[str, Any]:
    data = _read_bounded_json(path, "journey map")
    if not isinstance(data, dict) or data.get("schema_version") != 1:
        raise Refused("refusing: journey map schema_version must be 1")

    actor = data.get("actor")
    if not isinstance(actor, dict):
        raise Refused("refusing: journey map actor must be an object")
    _require_safe_identifier(actor.get("role"), "journey map actor.role")
    perms = actor.get("permissions_bitmask")
    if type(perms) is not int or perms < 0:
        raise Refused("refusing: journey map actor.permissions_bitmask must be a non-negative integer")

    fences_cfg = data.get("fences")
    if not isinstance(fences_cfg, dict):
        raise Refused("refusing: journey map fences must be an object")
    if (
        fences_cfg.get("staging_guild_id") != fenced.STAGING_GUILD_ID
        or fences_cfg.get("staging_application_id") != fenced.STAGING_APPLICATION_ID
        or fences_cfg.get("forbidden_live_guild_id") != fenced.LIVE_GUILD_ID
    ):
        raise Refused("refusing: journey map fences disagree with canonical staging constants")

    forbidden = data.get("forbidden_output")
    if not isinstance(forbidden, dict):
        raise Refused("refusing: journey map forbidden_output must be an object")
    _require_string_list(forbidden.get("substrings"), "journey map forbidden_output.substrings")

    steps = data.get("steps")
    if not isinstance(steps, list) or len(steps) != 2:
        raise Refused("refusing: journey map must define exactly two steps")
    if any(not isinstance(step, dict) for step in steps):
        raise Refused("refusing: journey map steps must be objects")

    help_step, follow_step = steps
    _require_safe_identifier(help_step.get("step_id"), "journey map steps[0].step_id")
    _require_safe_identifier(follow_step.get("step_id"), "journey map steps[1].step_id")
    help_cmd = help_step.get("command")
    follow_cmd = follow_step.get("command")
    if not isinstance(help_cmd, str) or not SAFE_COMMAND_RE.fullmatch(help_cmd):
        raise Refused("refusing: journey map steps[0].command is invalid")
    if not isinstance(follow_cmd, str) or not SAFE_COMMAND_RE.fullmatch(follow_cmd):
        raise Refused("refusing: journey map steps[1].command is invalid")

    help_reply = help_step.get("expected_reply")
    if not isinstance(help_reply, dict):
        raise Refused("refusing: journey map steps[0].expected_reply must be an object")
    if (
        type(help_reply.get("reply_count")) is not int
        or help_reply["reply_count"] != 1
        or type(help_reply.get("ephemeral")) is not bool
        or type(help_reply.get("mentions_suppressed")) is not bool
    ):
        raise Refused("refusing: journey map steps[0].expected_reply flags are invalid")
    _require_string_list(
        help_reply.get("required_content_substrings"),
        "journey map steps[0].expected_reply.required_content_substrings",
    )
    _require_string_list(
        help_reply.get("required_description_substrings"),
        "journey map steps[0].expected_reply.required_description_substrings",
    )
    if help_reply.get("lists_followup_command") != follow_cmd:
        raise Refused("refusing: journey map lists_followup_command disagrees with steps[1].command")

    brand = help_reply.get("embed_brand")
    if not isinstance(brand, dict):
        raise Refused("refusing: journey map embed_brand must be an object")
    color = brand.get("color")
    title = brand.get("title")
    footer_base = brand.get("footer_base")
    icon_url = brand.get("icon_url")
    if type(color) is not int or not (0 <= color <= 0xFFFFFF):
        raise Refused("refusing: journey map embed_brand.color is invalid")
    if not isinstance(title, str) or not title:
        raise Refused("refusing: journey map embed_brand.title is missing")
    if not isinstance(footer_base, str) or not footer_base:
        raise Refused("refusing: journey map embed_brand.footer_base is missing")
    if not isinstance(icon_url, str) or not icon_url.startswith("https://"):
        raise Refused("refusing: journey map embed_brand.icon_url must be https")

    follow_reply = follow_step.get("expected_reply")
    if not isinstance(follow_reply, dict):
        raise Refused("refusing: journey map steps[1].expected_reply must be an object")
    if (
        type(follow_reply.get("reply_count")) is not int
        or follow_reply["reply_count"] != 1
        or type(follow_reply.get("ephemeral")) is not bool
        or type(follow_reply.get("mentions_suppressed")) is not bool
    ):
        raise Refused("refusing: journey map steps[1].expected_reply flags are invalid")
    _require_string_list(
        follow_reply.get("required_content_substrings"),
        "journey map steps[1].expected_reply.required_content_substrings",
    )
    return data


def _parse_permission_bits(raw: Any, label: str) -> int | None:
    if raw is None:
        return None
    if isinstance(raw, str) and raw.isdecimal():
        return int(raw)
    raise Refused(f"refusing: invalid permission bitfield for {label}")


def load_inventory(
    inventory_path: Path = INVENTORY_PATH,
    publish_set_path: Path = PUBLISH_SET_PATH,
) -> dict[str, CommandSpec]:
    inv_doc = _read_bounded_json(inventory_path, "surface inventory")
    pub_doc = _read_bounded_json(publish_set_path, "publish set")
    if not isinstance(inv_doc, dict) or not isinstance(inv_doc.get("commands"), list):
        raise Refused("refusing: surface inventory lacks command list")
    if not isinstance(pub_doc, dict) or not isinstance(
        pub_doc.get("builtins_in_publish_order"), list
    ):
        raise Refused("refusing: publish set lacks builtins_in_publish_order")

    published_names = set(pub_doc["builtins_in_publish_order"])
    specs: dict[str, CommandSpec] = {}
    for row in inv_doc["commands"]:
        if not isinstance(row, dict) or not isinstance(row.get("name"), str):
            raise Refused("refusing: malformed command row in surface inventory")
        name = row["name"]
        perms = _parse_permission_bits(row.get("default_member_permissions"), name)
        specs[name] = CommandSpec(
            name=name,
            default_member_permissions=perms,
            published=name in published_names,
        )

    voice = pub_doc.get("voice")
    if isinstance(voice, dict):
        assistant = voice.get("assistant")
        if isinstance(assistant, dict) and isinstance(assistant.get("name"), str):
            name = assistant["name"]
            if name not in specs:
                specs[name] = CommandSpec(
                    name=name,
                    default_member_permissions=_parse_permission_bits(
                        assistant.get("default_member_permissions"), name
                    ),
                    published=False,
                )
    return specs


def _parse_allowed_mentions(raw: Any) -> tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...], bool]:
    if not isinstance(raw, dict):
        raise Refused("refusing: reply allowed_mentions must be an object")
    if not set(raw).issubset(ALLOWED_MENTIONS_KEYS):
        raise Refused("refusing: reply allowed_mentions contains unsupported keys")
    parse_raw = raw.get("parse")
    if not isinstance(parse_raw, list) or any(not isinstance(item, str) for item in parse_raw):
        raise Refused("refusing: reply allowed_mentions.parse must be a list of strings")
    users_raw = raw.get("users", [])
    if not isinstance(users_raw, list) or any(not isinstance(item, str) for item in users_raw):
        raise Refused("refusing: reply allowed_mentions.users must be a list of strings")
    roles_raw = raw.get("roles", [])
    if not isinstance(roles_raw, list) or any(not isinstance(item, str) for item in roles_raw):
        raise Refused("refusing: reply allowed_mentions.roles must be a list of strings")
    replied_user = raw.get("replied_user", False)
    if type(replied_user) is not bool:
        raise Refused("refusing: reply allowed_mentions.replied_user must be a boolean")
    return tuple(parse_raw), tuple(users_raw), tuple(roles_raw), replied_user


def parse_transcript(
    data: Any,
    *,
    forbidden_substrings: list[str] | None = None,
) -> JourneyTranscript:
    forbidden = forbidden_substrings or []
    if not isinstance(data, dict):
        raise Refused("refusing: transcript must be a JSON object")
    if data.get("schema_version") != 1:
        raise Refused("refusing: transcript schema_version must be 1")
    mode = data.get("mode")
    if mode != "offline-replay":
        raise Refused("refusing: replay runner accepts only mode='offline-replay'")
    build_sha = data.get("build_sha")
    if not isinstance(build_sha, str) or not SHA_RE.fullmatch(build_sha):
        raise Refused("refusing: transcript build_sha must be 40 lowercase hex characters")
    guild_id = data.get("guild_id")
    try:
        fenced.guild_fence(guild_id)
    except fenced.SmokeError as error:
        raise Refused(str(error)) from None
    app_id = data.get("application_id")
    if app_id != fenced.STAGING_APPLICATION_ID:
        raise Refused("refusing: application_id is not the TWO Staging application")

    actor_raw = data.get("actor")
    if not isinstance(actor_raw, dict):
        raise Refused("refusing: transcript actor must be an object")
    alias = _require_safe_identifier(actor_raw.get("alias"), "transcript actor alias", forbidden)
    role = _require_safe_identifier(actor_raw.get("role"), "transcript actor role", forbidden)
    perms = actor_raw.get("permissions_bitmask")
    if type(perms) is not int or perms < 0:
        raise Refused("refusing: transcript actor permissions_bitmask must be a non-negative integer")
    actor = ActorProfile(alias=alias, role=role, permissions_bitmask=perms)

    steps_raw = data.get("steps")
    if not isinstance(steps_raw, list) or len(steps_raw) != 2:
        raise Refused("refusing: transcript must contain exactly two steps")

    steps: list[StepTrace] = []
    for raw_step in steps_raw:
        if not isinstance(raw_step, dict):
            raise Refused("refusing: transcript step must be an object")
        step_id = _require_safe_identifier(
            raw_step.get("step_id"), "transcript step_id", forbidden
        )
        raw_command = raw_step.get("command")
        if not isinstance(raw_command, str) or _has_control_chars(raw_command):
            raise Refused("refusing: transcript command contains invalid or control characters")
        if _text_has_forbidden(raw_command, forbidden):
            raise Refused("refusing: transcript command failed public-safety scan")
        stripped_cmd = raw_command[1:] if raw_command.startswith("/") else raw_command
        normalized_cmd = stripped_cmd.lower()
        if SNOWFLAKE_SUBSTRING_RE.search(normalized_cmd) or not SAFE_COMMAND_RE.fullmatch(
            normalized_cmd
        ):
            raise Refused("refusing: transcript command is not a valid slash command name")
        duration_ms = raw_step.get("duration_ms")
        replies_raw = raw_step.get("replies")
        if type(duration_ms) is not int or duration_ms < 0:
            raise Refused("refusing: transcript duration_ms must be a non-negative integer")
        if not isinstance(replies_raw, list):
            raise Refused("refusing: transcript replies must be a list")

        replies: list[RecordedReply] = []
        for raw_reply in replies_raw:
            if not isinstance(raw_reply, dict):
                raise Refused("refusing: each reply must be a JSON object")
            ephemeral = raw_reply.get("ephemeral")
            if type(ephemeral) is not bool:
                raise Refused("refusing: reply ephemeral must be a boolean")
            parse_list, users_list, roles_list, replied_user = _parse_allowed_mentions(
                raw_reply.get("allowed_mentions")
            )
            content = raw_reply.get("content", "")
            if not isinstance(content, str):
                raise Refused("refusing: reply content must be a string")
            embeds = raw_reply.get("embeds", [])
            if not isinstance(embeds, list) or any(not isinstance(e, dict) for e in embeds):
                raise Refused("refusing: reply embeds must be a list of objects")
            replies.append(
                RecordedReply(
                    ephemeral=ephemeral,
                    allowed_mentions_parse=parse_list,
                    allowed_mentions_users=users_list,
                    allowed_mentions_roles=roles_list,
                    allowed_mentions_replied_user=replied_user,
                    content=content,
                    embeds=tuple(embeds),
                )
            )
        steps.append(
            StepTrace(
                step_id=step_id,
                command=normalized_cmd,
                replies=tuple(replies),
                duration_ms=duration_ms,
            )
        )

    return JourneyTranscript(
        schema_version=1,
        mode=mode,
        build_sha=build_sha,
        guild_id=guild_id,
        application_id=app_id,
        actor=actor,
        steps=tuple(steps),
    )


def _collect_strings(value: Any, out: list[str]) -> None:
    if isinstance(value, str):
        out.append(value)
    elif isinstance(value, dict):
        for item in value.values():
            _collect_strings(item, out)
    elif isinstance(value, (list, tuple)):
        for item in value:
            _collect_strings(item, out)


def _reply_visible_text(reply: RecordedReply) -> list[str]:
    parts = [reply.content]
    for embed in reply.embeds:
        for key in ("title", "description"):
            value = embed.get(key)
            if isinstance(value, str):
                parts.append(value)
        footer = embed.get("footer")
        if isinstance(footer, dict):
            value = footer.get("text")
            if isinstance(value, str):
                parts.append(value)
        fields = embed.get("fields", [])
        if isinstance(fields, list):
            for field in fields:
                if isinstance(field, dict):
                    for key in ("name", "value"):
                        value = field.get(key)
                        if isinstance(value, str):
                            parts.append(value)
    return parts


def _reply_text_segments(reply: RecordedReply) -> list[str]:
    parts = [reply.content]
    for embed in reply.embeds:
        _collect_strings(embed, parts)
    return parts


def _has_usable_body(reply: RecordedReply) -> bool:
    return any(part.strip() for part in _reply_visible_text(reply))


def _text_has_forbidden(text: str, forbidden_substrings: list[str]) -> bool:
    if any(needle in text for needle in forbidden_substrings):
        return True
    if DISCORD_MENTION_RE.search(text) or SNOWFLAKE_SUBSTRING_RE.search(text):
        return True
    if DISCORD_BOT_AUTH_RE.search(text) or DISCORD_DOTTED_TOKEN_RE.search(text):
        return True
    return any(marker.search(text) for marker in check_run_record.SECRET_MARKERS)


def _contains_forbidden(reply: RecordedReply, forbidden_substrings: list[str]) -> bool:
    combined = "\n".join(_reply_text_segments(reply))
    return _text_has_forbidden(combined, forbidden_substrings)


def _valid_help_footer(footer_text: Any, footer_base: str) -> str | None:
    if footer_text == footer_base:
        return footer_base
    if not isinstance(footer_text, str):
        return None
    match = PAGED_FOOTER_RE.fullmatch(footer_text)
    if match is None:
        return None
    page, count = int(match.group(1)), int(match.group(2))
    if page == 1 and 2 <= count <= MAX_HELP_PAGES:
        return footer_text
    return None


def _extract_help_commands(embed: dict[str, Any]) -> tuple[set[str], set[str]]:
    everyone: set[str] = set()
    gated: set[str] = set()
    fields = embed.get("fields", [])
    if not isinstance(fields, list):
        return everyone, gated
    for field in fields:
        if not isinstance(field, dict):
            continue
        value = field.get("value")
        if not isinstance(value, str):
            continue
        target = gated if value.startswith("Needs ") else everyone
        for match in COMMAND_TOKEN_RE.finditer(value):
            target.add(match.group(1))
    return everyone, gated


def _mapped_actor(journey_map: dict[str, Any]) -> ActorProfile:
    return ActorProfile(
        alias="mapped-member",
        role=journey_map["actor"]["role"],
        permissions_bitmask=journey_map["actor"]["permissions_bitmask"],
    )


def _validate_help_embed(
    embed: dict[str, Any],
    journey_map: dict[str, Any],
    inventory: dict[str, CommandSpec],
    mapped_actor: ActorProfile,
    forbidden_substrings: list[str],
) -> tuple[set[str], list[ViolationCode]]:
    help_contract = journey_map["steps"][0]["expected_reply"]
    brand = help_contract["embed_brand"]
    violations: list[ViolationCode] = []

    footer_text = (
        embed.get("footer", {}).get("text")
        if isinstance(embed.get("footer"), dict)
        else None
    )
    valid_footer = _valid_help_footer(footer_text, brand["footer_base"])
    expected_brand = {
        "color": brand["color"],
        "footer_text": valid_footer or brand["footer_base"],
        "icon_url": brand["icon_url"],
    }
    if valid_footer is None or embed_smoke.brand_fault(embed, expected_brand) is not None:
        violations.append(ViolationCode.HELP_BRAND_MISMATCH)
    if embed.get("title") != brand["title"]:
        violations.append(ViolationCode.HELP_BRAND_MISMATCH)
    description = embed.get("description")
    if not isinstance(description, str) or any(
        snippet not in description
        for snippet in help_contract["required_description_substrings"]
    ):
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)

    embed_strings: list[str] = []
    _collect_strings(embed, embed_strings)
    if _text_has_forbidden("\n".join(embed_strings), forbidden_substrings):
        violations.append(ViolationCode.FORBIDDEN_OUTPUT)

    listed_for_everyone, listed_gated = _extract_help_commands(embed)
    for listed_cmd in listed_for_everyone:
        listed_spec = inventory.get(listed_cmd)
        if listed_spec is None or not listed_spec.published:
            violations.append(ViolationCode.COMMAND_NOT_PUBLISHED)
        elif not actor_can_use(mapped_actor, listed_spec):
            violations.append(ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE)
    for gated_cmd in listed_gated:
        gated_spec = inventory.get(gated_cmd)
        if gated_spec is None or not gated_spec.published:
            violations.append(ViolationCode.COMMAND_NOT_PUBLISHED)

    return listed_for_everyone, list(_dedupe_codes(violations))


def actor_can_use(actor: ActorProfile, spec: CommandSpec) -> bool:
    req = spec.default_member_permissions
    if req is None:
        return True
    if actor.permissions_bitmask & ADMIN_BIT:
        return True
    if req == 0:
        return False
    return (actor.permissions_bitmask & req) == req


def _mentions_are_suppressed(reply: RecordedReply) -> bool:
    return (
        reply.allowed_mentions_parse == ()
        and reply.allowed_mentions_users == ()
        and reply.allowed_mentions_roles == ()
        and reply.allowed_mentions_replied_user is False
    )


def _check_reply_envelope(
    replies: tuple[RecordedReply, ...],
    *,
    expect_ephemeral: bool,
    expect_mentions_suppressed: bool,
    forbidden_substrings: list[str],
) -> tuple[RecordedReply | None, list[ViolationCode]]:
    violations: list[ViolationCode] = []
    if len(replies) == 0:
        return None, [ViolationCode.MISSING_RESPONSE]
    if len(replies) > 1:
        violations.append(ViolationCode.DUPLICATE_RESPONSE)
    reply = replies[0]
    if not _has_usable_body(reply):
        violations.append(ViolationCode.EMPTY_RESPONSE)
    if reply.ephemeral is not expect_ephemeral:
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
    if expect_mentions_suppressed and not _mentions_are_suppressed(reply):
        violations.append(ViolationCode.FORBIDDEN_OUTPUT)
    if any(_contains_forbidden(item, forbidden_substrings) for item in replies):
        violations.append(ViolationCode.FORBIDDEN_OUTPUT)
    return reply, violations


def _dedupe_codes(codes: list[ViolationCode]) -> tuple[ViolationCode, ...]:
    seen: list[ViolationCode] = []
    for code in codes:
        if code not in seen:
            seen.append(code)
    return tuple(seen)


def _safe_command_label(command: str, inventory: dict[str, CommandSpec]) -> str:
    return command if command in inventory else "unmapped"


def verify_journey(
    journey_map: dict[str, Any],
    inventory: dict[str, CommandSpec],
    transcript: JourneyTranscript,
) -> ReplayReport:
    started = time.monotonic()
    forbidden_substrings = list(journey_map["forbidden_output"]["substrings"])
    mapped_actor = _mapped_actor(journey_map)
    mapped_role = mapped_actor.role
    mapped_perms = mapped_actor.permissions_bitmask
    actor_matches = (
        transcript.actor.role == mapped_role
        and transcript.actor.permissions_bitmask == mapped_perms
    )

    mapped_help_step = journey_map["steps"][0]
    mapped_follow_step = journey_map["steps"][1]
    help_contract = mapped_help_step["expected_reply"]
    followup_contract = mapped_follow_step["expected_reply"]
    help_step, followup_step = transcript.steps

    help_violations: list[ViolationCode] = []
    listed_for_everyone: set[str] = set()
    if not actor_matches:
        help_violations.append(ViolationCode.ACTOR_MISMATCH)
    if (
        help_step.step_id != mapped_help_step["step_id"]
        or help_step.command != mapped_help_step["command"]
    ):
        help_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
    help_reply, env_violations = _check_reply_envelope(
        help_step.replies,
        expect_ephemeral=help_contract["ephemeral"],
        expect_mentions_suppressed=help_contract["mentions_suppressed"],
        forbidden_substrings=forbidden_substrings,
    )
    help_violations.extend(env_violations)

    if help_reply is not None and ViolationCode.EMPTY_RESPONSE not in help_violations:
        for snippet in help_contract["required_content_substrings"]:
            if snippet not in help_reply.content:
                help_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        if len(help_reply.embeds) != 1:
            help_violations.append(ViolationCode.HELP_BRAND_MISMATCH)
        else:
            listed_for_everyone, embed_violations = _validate_help_embed(
                help_reply.embeds[0],
                journey_map,
                inventory,
                mapped_actor,
                forbidden_substrings,
            )
            help_violations.extend(embed_violations)

    help_codes = _dedupe_codes(help_violations)
    help_cmd_label = _safe_command_label(help_step.command, inventory)
    help_outcome = StepOutcome(
        step_id=mapped_help_step["step_id"],
        command=help_cmd_label,
        result="pass" if not help_codes else "fail",
        reply_count=len(help_step.replies),
        duration_ms=help_step.duration_ms,
        violations=help_codes,
        detail=(
            "single branded ephemeral /help reply verified"
            if not help_codes
            else "failed: " + ", ".join(code.value for code in help_codes)
        ),
    )

    follow_violations: list[ViolationCode] = []
    if not actor_matches:
        follow_violations.append(ViolationCode.ACTOR_MISMATCH)
    if (
        followup_step.step_id != mapped_follow_step["step_id"]
        or followup_step.command != mapped_follow_step["command"]
    ):
        follow_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)

    spec = inventory.get(followup_step.command)
    if spec is None or not spec.published:
        follow_violations.append(ViolationCode.COMMAND_NOT_PUBLISHED)
    else:
        if not actor_can_use(mapped_actor, spec):
            follow_violations.append(ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE)
        if followup_step.command == mapped_help_step["command"]:
            follow_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        elif followup_step.command not in listed_for_everyone:
            follow_violations.append(ViolationCode.FOLLOWUP_NOT_LISTED_IN_HELP)

    follow_reply, follow_env_violations = _check_reply_envelope(
        followup_step.replies,
        expect_ephemeral=followup_contract["ephemeral"],
        expect_mentions_suppressed=followup_contract["mentions_suppressed"],
        forbidden_substrings=forbidden_substrings,
    )
    follow_violations.extend(follow_env_violations)

    if follow_reply is not None and ViolationCode.EMPTY_RESPONSE not in follow_violations:
        for snippet in followup_contract["required_content_substrings"]:
            if snippet not in follow_reply.content:
                follow_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)

    follow_codes = _dedupe_codes(follow_violations)
    follow_cmd_label = _safe_command_label(followup_step.command, inventory)
    follow_outcome = StepOutcome(
        step_id=mapped_follow_step["step_id"],
        command=follow_cmd_label,
        result="pass" if not follow_codes else "fail",
        reply_count=len(followup_step.replies),
        duration_ms=followup_step.duration_ms,
        violations=follow_codes,
        detail=(
            f"single usable /{follow_cmd_label} reply verified for {mapped_role}"
            if not follow_codes
            else "failed: " + ", ".join(code.value for code in follow_codes)
        ),
    )

    outcomes = (help_outcome, follow_outcome)
    verdict = "PASS" if all(item.result == "pass" for item in outcomes) else "FAIL"
    elapsed_ms = round((time.monotonic() - started) * 1000)
    return ReplayReport(
        mode=transcript.mode,
        mock=True,
        build_sha=transcript.build_sha,
        guild_scope="staging-synthetic",
        actor_role=mapped_role,
        verdict=verdict,
        refusal=None,
        steps=outcomes,
        total_duration_ms=elapsed_ms,
    )


def verify_rust_payload_bundle(
    payload_path: Path,
    journey_map: dict[str, Any],
    inventory: dict[str, CommandSpec] | None = None,
) -> None:
    try:
        expected, embeds = embed_smoke.load_payloads(payload_path)
    except embed_smoke.Refused as error:
        raise Refused(str(error)) from None
    resolved_inventory = inventory if inventory is not None else load_inventory()
    help_contract = journey_map["steps"][0]["expected_reply"]
    brand = help_contract["embed_brand"]
    help_embed = embeds["help"]
    help_expected = expected["help"]
    if help_expected["color"] != brand["color"] or help_expected["icon_url"] != brand["icon_url"]:
        raise Refused("refusing: Rust payload bundle brand expectations disagree with journey map")
    if _valid_help_footer(help_expected["footer_text"], brand["footer_base"]) is None:
        raise Refused("refusing: Rust payload bundle help footer disagrees with journey map")
    if help_embed.get("title") != brand["title"]:
        raise Refused("refusing: Rust payload bundle help title disagrees with journey map")
    description = help_embed.get("description")
    if not isinstance(description, str) or any(
        snippet not in description for snippet in help_contract["required_description_substrings"]
    ):
        raise Refused("refusing: Rust payload bundle help description disagrees with journey map")

    mapped_actor = _mapped_actor(journey_map)
    forbidden = list(journey_map["forbidden_output"]["substrings"])
    listed_for_everyone, violations = _validate_help_embed(
        help_embed, journey_map, resolved_inventory, mapped_actor, forbidden
    )
    if ViolationCode.FORBIDDEN_OUTPUT in violations:
        raise Refused("refusing: Rust payload bundle help embed contains forbidden output")
    if ViolationCode.COMMAND_NOT_PUBLISHED in violations:
        raise Refused(
            "refusing: Rust payload bundle help embed lists unpublished or unmapped command"
        )
    if ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE in violations:
        raise Refused(
            "refusing: Rust payload bundle help embed lists command unavailable to mapped member"
        )
    if help_contract["lists_followup_command"] not in listed_for_everyone:
        raise Refused("refusing: Rust payload bundle help embed does not list follow-up command")
    if violations:
        raise Refused("refusing: Rust payload bundle help embed failed journey contract")


def _assert_redacted_evidence(evidence: dict[str, Any], forbidden_substrings: list[str]) -> None:
    scrubbed = dict(evidence)
    scrubbed.pop("build_sha", None)
    serialized = json.dumps(scrubbed, sort_keys=True)
    if _text_has_forbidden(serialized, forbidden_substrings):
        raise Refused("refusing: redacted evidence failed public-safety scan")


def _write_evidence_atomic(path: Path, serialized: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            dir=path.parent,
            prefix=".tmp-help-evidence-",
            suffix=".json",
            delete=False,
        ) as handle:
            tmp_path = Path(handle.name)
            handle.write(serialized)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, path)
        tmp_path = None
    finally:
        if tmp_path is not None:
            tmp_path.unlink(missing_ok=True)


def _execute_replay(
    *,
    transcript_path: Path = DEFAULT_TRANSCRIPT_PATH,
    map_path: Path = DEFAULT_MAP_PATH,
    inventory_path: Path = INVENTORY_PATH,
    publish_set_path: Path = PUBLISH_SET_PATH,
    rust_payloads_path: Path | None = None,
) -> tuple[ReplayReport, list[str]]:
    started = time.monotonic()
    forbidden: list[str] = []
    try:
        journey_map = load_journey_map(map_path)
        forbidden = list(journey_map["forbidden_output"]["substrings"])
        inventory = load_inventory(inventory_path, publish_set_path)
        raw_transcript = _read_bounded_json(transcript_path, "transcript")
        transcript = parse_transcript(raw_transcript, forbidden_substrings=forbidden)
        if rust_payloads_path is not None:
            verify_rust_payload_bundle(rust_payloads_path, journey_map, inventory)
    except Refused as error:
        return (
            ReplayReport(
                mode="offline-replay",
                mock=True,
                build_sha="unknown",
                guild_scope="refused",
                actor_role="unknown",
                verdict="REFUSED",
                refusal=str(error),
                steps=(),
                total_duration_ms=round((time.monotonic() - started) * 1000),
            ),
            forbidden,
        )
    return verify_journey(journey_map, inventory, transcript), forbidden


def run_replay(
    *,
    transcript_path: Path = DEFAULT_TRANSCRIPT_PATH,
    map_path: Path = DEFAULT_MAP_PATH,
    inventory_path: Path = INVENTORY_PATH,
    publish_set_path: Path = PUBLISH_SET_PATH,
    rust_payloads_path: Path | None = None,
) -> ReplayReport:
    report, _ = _execute_replay(
        transcript_path=transcript_path,
        map_path=map_path,
        inventory_path=inventory_path,
        publish_set_path=publish_set_path,
        rust_payloads_path=rust_payloads_path,
    )
    return report


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--transcript",
        type=Path,
        default=DEFAULT_TRANSCRIPT_PATH,
        help="path to synthetic member journey transcript JSON",
    )
    parser.add_argument(
        "--map",
        type=Path,
        default=DEFAULT_MAP_PATH,
        help="path to journey-map.json",
    )
    parser.add_argument(
        "--rust-payloads",
        type=Path,
        default=None,
        help="optional help_embed_smoke_payloads JSON to cross-check against the journey map",
    )
    parser.add_argument(
        "--evidence",
        type=Path,
        default=None,
        help="optional output path for the redacted evidence JSON",
    )
    args = parser.parse_args(argv)

    report, forbidden = _execute_replay(
        transcript_path=args.transcript,
        map_path=args.map,
        rust_payloads_path=args.rust_payloads,
    )
    if report.refusal is not None:
        print(f"REFUSED {_sanitize_log_text(report.refusal)}")
    for step in report.steps:
        print(step.line())
    print(f"VERDICT {report.verdict}")

    if args.evidence is not None:
        evidence = report.evidence()
        _assert_redacted_evidence(evidence, forbidden)
        serialized = json.dumps(evidence, indent=2, sort_keys=True) + "\n"
        _write_evidence_atomic(args.evidence, serialized)
    return report.exit_code()


if __name__ == "__main__":
    sys.exit(main())
