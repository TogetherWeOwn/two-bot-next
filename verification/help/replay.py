#!/usr/bin/env python3
"""Deterministic offline replay verifier for the TWO Bot member /help journey."""

from __future__ import annotations

import argparse
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from enum import Enum
import io
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time
from typing import Literal, NotRequired, TypedDict, overload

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
HTTP_URL_RE = re.compile(
    r"(?<![A-Za-z0-9_-])https?://[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+(?::\d+)?"
    r"(?:/(?:<[A-Za-z0-9_-]+>|[A-Za-z0-9_~%-]+(?:\.[A-Za-z0-9_~%-]+)*))*/?",
    re.IGNORECASE,
)
COMMAND_TOKEN_RE = re.compile(
    r"(?<![A-Za-z0-9/-])(?P<lead>_*)(?P<slashes>/+)"
    r"(?P<name>(?:[A-Za-z0-9_-]|\\_)(?:[A-Za-z0-9_/-]|\\_)*\\?)"
)
MAX_GUILD_COMMANDS = 100
MAX_EMBED_FIELDS = 25
EXPECTED_HELP_REPLY_CONTENT = (
    "[Terms of Use](<https://togetherweown.com/terms>) · "
    "[Privacy Policy](<https://togetherweown.com/privacy>)"
)
HELP_HEADING_RE = re.compile(r"^\*\*Server commands\*\* \(([1-9][0-9]*) live\)$", re.ASCII)
HELP_CLOSING_NOTE = (
    "This is the last confirmed command list. Your picker hides gated commands you cannot use."
)
HELP_TASK_RANK_LINE = (
    "**Check your progress** · Run `/rank` to see your XP, level, and server rank."
)
HELP_TASK_VOICE_NAME_LINE = (
    "**Rename your voice room** · In your temporary room, run `/name` and choose **Custom name**."
)
RSVP_ATTENDANCE_NOTES: tuple[str, ...] = (
    "Paste the event id or link, e.g. https://discord.com/events/<server-id>/<event-id>.",
    "Totals include your saved response and saved time; live event availability is not checked.",
)
CANONICAL_COMMAND_ITEM_RE = re.compile(r"^/(?P<name>(?:[a-z0-9-]|\\_)+)$", re.ASCII)
HELP_EMBED_ALLOWED_KEYS = frozenset({"type", "title", "description", "color", "footer", "fields"})
HELP_FOOTER_ALLOWED_KEYS = frozenset({"text", "icon_url"})
HELP_FIELD_ALLOWED_KEYS = frozenset({"name", "value", "inline"})
MAX_STORED_XP = 9_007_199_254_740_991
RANK_DISPLAY_NAME_LIMIT = 512
RANK_NAME_RE = re.compile(
    r"\*\*(?P<name>(?:[^\x00-\x1f\x7f\\`*_~|\[\]]|\\[\\`*_~|\[\]])+)\*\*"
)
RANK_LEVEL_RE = re.compile(
    r"Level \*\*(?P<level>0|[1-9][0-9]{0,5})\*\* · Rank \*\*"
    r"(?:#(?P<rank>[1-9][0-9]{0,19})\*\* of \*\*(?P<count>[1-9][0-9]{0,19})\*\*"
    r"|Unranked\*\* \(no XP recorded\))"
)


@dataclass(frozen=True)
class HelpGroupSpec:
    title: str
    required_header: str | None
    required_permissions: int | None
    commands: frozenset[str] | None
    allowed_notes: tuple[str, ...] = ()
    note_anchor_command: str | None = None
    anchored: bool = False


_HELP_GROUPS: tuple[HelpGroupSpec, ...] = (
    HelpGroupSpec("Leveling", None, None, frozenset({"rank", "leaderboard"})),
    HelpGroupSpec("Discovery", None, None, frozenset({"help", "next-event"})),
    HelpGroupSpec("Privacy", None, None, frozenset({"privacy"})),
    HelpGroupSpec("Pickers", None, None, frozenset({"reopen"})),
    HelpGroupSpec("Welcome preview", "Needs Manage Server", 32, frozenset({"welcome-preview"})),
    HelpGroupSpec(
        "Community check-in", "Needs Manage Events", 8589934592, frozenset({"attendance"})
    ),
    HelpGroupSpec(
        "Automations",
        "Needs Manage Server",
        32,
        frozenset(
            {
                "command",
                "command-remove",
                "command-list",
                "command-inspect",
                "command-clone",
                "command-disable",
                "command-enable",
                "command-edit",
                "schedule",
                "schedule-remove",
                "schedule-list",
                "sticky",
                "sticky-remove",
            }
        ),
    ),
    HelpGroupSpec("Giveaways", "Needs Manage Server", 32, frozenset({"giveaway"})),
    HelpGroupSpec(
        "RSVPs",
        None,
        None,
        frozenset({"rsvp", "rsvp-attendance"}),
        allowed_notes=RSVP_ATTENDANCE_NOTES,
        note_anchor_command="rsvp-attendance",
    ),
    HelpGroupSpec(
        "Looking for group",
        "Needs Manage Events",
        8589934592,
        frozenset({"lfg", "lfg-close", "lfg-edit", "lfg-list"}),
    ),
    HelpGroupSpec(
        "Feed relays",
        "Needs Manage Server",
        32,
        frozenset(
            {
                "feed-add",
                "feed-remove",
                "feed-pause",
                "feed-resume",
                "feed-list",
                "feed-inspect",
            }
        ),
    ),
    HelpGroupSpec(
        "Bans", "Needs Ban Members", 4, frozenset({"ban", "tempban", "tempban-list"})
    ),
    HelpGroupSpec(
        "Kick",
        "Needs Kick Members, or a tracked voice room for a vote",
        2,
        frozenset({"kick"}),
    ),
    HelpGroupSpec(
        "Timeouts and warnings",
        "Needs Moderate Members",
        1099511627776,
        frozenset({"timeout", "warn", "moderation-recent"}),
    ),
    HelpGroupSpec(
        "Message cleanup",
        "Needs Manage Messages",
        8192,
        frozenset({"purge", "purge-preview"}),
    ),
    HelpGroupSpec(
        "Channel slowmode and locks",
        "Needs Manage Channels",
        16,
        frozenset({"slowmode", "lockdown", "unlock", "channel-inspect"}),
    ),
    HelpGroupSpec(
        "Staging AutoMod preview",
        "Needs Manage Server",
        32,
        frozenset({"automod-preview"}),
    ),
    HelpGroupSpec(
        "Game activity (private, live guild unavailable)",
        "Needs Manage Server",
        32,
        frozenset({"game-mix"}),
    ),
    HelpGroupSpec("Server activity", "Needs Manage Server", 32, frozenset({"stats"})),
    HelpGroupSpec(
        "Voice rooms",
        None,
        None,
        frozenset(
            {
                "setup",
                "ping",
                "invite",
                "reclaim",
                "transfer",
                "name",
                "private",
                "public",
                "limit",
                "unlimit",
                "myroom",
                "room-access-inspect",
            }
        ),
        anchored=True,
    ),
    HelpGroupSpec(
        "Voice room admin",
        "Needs Manage Channels",
        16,
        frozenset(
            {
                "create",
                "textchannels",
                "access",
                "logging",
                "position",
                "group",
                "inheritpermissions",
                "defaultlimit",
                "alwaysprivate",
            }
        ),
        anchored=True,
    ),
    HelpGroupSpec(
        "Voice room settings",
        "Needs Manage Server",
        32,
        frozenset({"export", "import"}),
        anchored=True,
    ),
    HelpGroupSpec("Custom", None, None, None),
)
HELP_GROUP_SPECS: dict[str, HelpGroupSpec] = {group.title: group for group in _HELP_GROUPS}
GATED_FIELD_HEADERS: dict[str, int] = {
    group.required_header: group.required_permissions
    for group in _HELP_GROUPS
    if group.required_header is not None and group.required_permissions is not None
}
UNANCHORED_BUILTIN_COMMANDS: frozenset[str] = frozenset(
    cmd
    for group in _HELP_GROUPS
    if not group.anchored and group.commands is not None
    for cmd in group.commands
)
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
class JourneyActor:
    role: str
    permissions_bitmask: int


@dataclass(frozen=True)
class JourneyFences:
    staging_guild_id: str
    staging_application_id: str
    forbidden_live_guild_id: str

    def __getitem__(self, key: str) -> str:
        if key == "staging_guild_id":
            return self.staging_guild_id
        if key == "staging_application_id":
            return self.staging_application_id
        if key == "forbidden_live_guild_id":
            return self.forbidden_live_guild_id
        raise KeyError(key)


@dataclass(frozen=True)
class EmbedBrand:
    color: int
    title: str
    footer_base: str
    icon_url: str


@dataclass(frozen=True)
class ExpectedBrand:
    color: int
    footer_text: str
    icon_url: str | None


@dataclass(frozen=True)
class HelpExpectedReply:
    reply_count: int
    ephemeral: bool
    mentions_suppressed: bool
    required_content_substrings: tuple[str, ...]
    required_description_substrings: tuple[str, ...]
    lists_followup_command: str
    embed_brand: EmbedBrand


@dataclass(frozen=True)
class FollowupExpectedReply:
    reply_count: int
    ephemeral: bool
    mentions_suppressed: bool
    required_content_substrings: tuple[str, ...]


@dataclass(frozen=True)
class HelpStepSpec:
    step_id: str
    command: str
    expected_reply: HelpExpectedReply


@dataclass(frozen=True)
class FollowupStepSpec:
    step_id: str
    command: str
    expected_reply: FollowupExpectedReply


@dataclass(frozen=True)
class JourneyMap:
    schema_version: int
    actor: JourneyActor
    fences: JourneyFences
    forbidden_substrings: tuple[str, ...]
    help_step: HelpStepSpec
    followup_step: FollowupStepSpec
    reused_artifacts: tuple[str, ...]

    @overload
    def __getitem__(self, key: Literal["fences"]) -> JourneyFences: ...

    @overload
    def __getitem__(self, key: Literal["reused_artifacts"]) -> tuple[str, ...]: ...

    def __getitem__(self, key: str) -> JourneyFences | tuple[str, ...]:
        if key == "fences":
            return self.fences
        if key == "reused_artifacts":
            return self.reused_artifacts
        raise KeyError(key)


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
class EmbedFooter:
    text: str | None
    icon_url: script_intake.JsonValue


@dataclass(frozen=True)
class EmbedField:
    name: str | None
    value: str | None


@dataclass(frozen=True)
class EmbedData:
    title: str | None
    description: str | None
    color: int | None
    footer: EmbedFooter | None
    has_author: bool
    fields: tuple[EmbedField, ...]
    all_strings: tuple[str, ...]
    has_extra_keys: bool = False
    has_malformed_fields: bool = False


@dataclass(frozen=True)
class RustPayloadBundle:
    expected: dict[str, ExpectedBrand]
    embeds: dict[str, EmbedData]


@dataclass(frozen=True)
class RecordedReply:
    ephemeral: bool
    allowed_mentions_parse: tuple[str, ...]
    content: str
    embeds: tuple[EmbedData, ...]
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
    steps: tuple[StepTrace, StepTrace]


class StepEvidenceRecord(TypedDict):
    step_id: str
    command: str
    result: str
    reply_count: int
    duration_ms: int
    detail: str
    violations: NotRequired[list[str]]


class ReplayEvidenceRecord(TypedDict):
    schema: str
    mode: str
    mock: bool
    build_sha: str
    guild_scope: str
    actor_role: str
    verdict: str
    steps: list[StepEvidenceRecord]
    total_duration_ms: int
    unverified: list[str]
    refusal: NotRequired[str]


class _CliArgs(argparse.Namespace):
    transcript: Path = DEFAULT_TRANSCRIPT_PATH
    map: Path = DEFAULT_MAP_PATH
    rust_payloads: Path | None = None
    evidence: Path | None = None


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

    def record(self) -> StepEvidenceRecord:
        out: StepEvidenceRecord = {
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

    def evidence(self) -> ReplayEvidenceRecord:
        out: ReplayEvidenceRecord = {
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


def _require_safe_identifier(
    value: object,
    label: str,
    forbidden: Sequence[str] | None = None,
) -> str:
    if not isinstance(value, str) or _has_control_chars(value):
        raise Refused(f"refusing: {label} contains invalid or control characters")
    if SNOWFLAKE_SUBSTRING_RE.search(value):
        raise Refused(f"refusing: {label} must not contain numeric snowflake IDs")
    if not SAFE_IDENTIFIER_RE.fullmatch(value):
        raise Refused(f"refusing: {label} must be a synthetic ASCII identifier")
    if _text_has_forbidden(value, forbidden or ()):
        raise Refused(f"refusing: {label} failed public-safety scan")
    return value


def _require_string_list(
    value: script_intake.JsonValue,
    label: str,
    *,
    allow_empty: bool = False,
) -> tuple[str, ...]:
    if not isinstance(value, list) or (not allow_empty and not value):
        raise Refused(f"refusing: {label} must be a non-empty list of strings")
    items: list[str] = []
    for item in value:
        if not isinstance(item, str) or not item:
            raise Refused(f"refusing: {label} entries must be non-empty strings")
        items.append(item)
    return tuple(items)


def _call_overflow_reader(
    reader: Callable[[io.BufferedReader, int], object],
    handle: io.BufferedReader,
    limit: int,
) -> bytes:
    raw = reader(handle, limit)
    if not isinstance(raw, bytes):
        raise Refused("refusing: input stream did not return bytes")
    return raw


def _read_bounded_bytes(path: Path, cap: int, unreadable_msg: str, cap_msg: str) -> bytes:
    try:
        with path.open("rb") as handle:
            raw = _call_overflow_reader(script_intake.read_with_overflow, handle, cap)
    except OSError:
        raise Refused(unreadable_msg) from None
    if len(raw) > cap:
        raise Refused(cap_msg)
    return raw


def _read_bounded_json(path: Path, label: str, *, max_depth: int = 32) -> script_intake.JsonValue:
    raw = _read_bounded_bytes(
        path,
        INPUT_CAP_BYTES,
        f"refusing: {label} unreadable",
        f"refusing: {label} exceeds byte cap",
    )
    try:
        return script_intake.parse_json(raw, max_depth=max_depth)
    except (ValueError, UnicodeDecodeError, RecursionError):
        raise Refused(f"refusing: {label} is not valid bounded JSON") from None


def _check_guild_fence(guild_id: object) -> str:
    if not isinstance(guild_id, str) or not guild_id:
        raise Refused("refusing: no staging guild id given ($DISCORD_STAGING_GUILD_ID)")
    if guild_id == fenced.LIVE_GUILD_ID:
        raise Refused("refusing: live guild id must never be smoked")
    if guild_id != fenced.STAGING_GUILD_ID:
        raise Refused("refusing: not the TWO Staging guild id")
    return fenced.STAGING_GUILD_ID


def _collect_json_strings(value: script_intake.JsonValue, out: list[str]) -> None:
    if isinstance(value, str):
        out.append(value)
    elif isinstance(value, script_intake.JsonObject):
        for key in script_intake.field_names(value):
            _collect_json_strings(script_intake.optional_value(value, key), out)
    elif isinstance(value, list):
        for item in value:
            _collect_json_strings(item, out)


def _parse_embed(raw: script_intake.JsonObject) -> EmbedData:
    raw_type = script_intake.optional_value(raw, "type")
    raw_title = script_intake.optional_value(raw, "title")
    title = raw_title if isinstance(raw_title, str) else None

    raw_description = script_intake.optional_value(raw, "description")
    description = raw_description if isinstance(raw_description, str) else None

    raw_color = script_intake.optional_value(raw, "color")
    color = raw_color if isinstance(raw_color, int) and not isinstance(raw_color, bool) else None

    has_extra_keys = (raw_type is not None and raw_type != "rich") or any(
        script_intake.optional_value(raw, key) is not None
        for key in script_intake.field_names(raw)
        if key not in HELP_EMBED_ALLOWED_KEYS
    )

    raw_footer = script_intake.optional_value(raw, "footer")
    footer: EmbedFooter | None = None
    if isinstance(raw_footer, script_intake.JsonObject):
        raw_footer_text = script_intake.optional_value(raw_footer, "text")
        footer = EmbedFooter(
            text=raw_footer_text if isinstance(raw_footer_text, str) else None,
            icon_url=script_intake.optional_value(raw_footer, "icon_url"),
        )
        if any(
            script_intake.optional_value(raw_footer, key) is not None
            for key in script_intake.field_names(raw_footer)
            if key not in HELP_FOOTER_ALLOWED_KEYS
        ):
            has_extra_keys = True
    elif raw_footer is not None:
        has_extra_keys = True

    has_author = script_intake.optional_value(raw, "author") is not None

    fields: list[EmbedField] = []
    has_malformed_fields = False
    raw_fields = script_intake.optional_value(raw, "fields")
    if isinstance(raw_fields, list):
        for raw_field in raw_fields:
            if isinstance(raw_field, script_intake.JsonObject):
                raw_name = script_intake.optional_value(raw_field, "name")
                raw_value = script_intake.optional_value(raw_field, "value")
                raw_inline = script_intake.optional_value(raw_field, "inline")
                if any(
                    script_intake.optional_value(raw_field, key) is not None
                    for key in script_intake.field_names(raw_field)
                    if key not in HELP_FIELD_ALLOWED_KEYS
                ) or (raw_inline is not None and not isinstance(raw_inline, bool)):
                    has_malformed_fields = True
                fields.append(
                    EmbedField(
                        name=raw_name if isinstance(raw_name, str) else None,
                        value=raw_value if isinstance(raw_value, str) else None,
                    )
                )
            else:
                has_malformed_fields = True
    elif raw_fields is not None:
        has_malformed_fields = True

    all_strings: list[str] = []
    _collect_json_strings(raw, all_strings)
    return EmbedData(
        title=title,
        description=description,
        color=color,
        footer=footer,
        has_author=has_author,
        fields=tuple(fields),
        all_strings=tuple(all_strings),
        has_extra_keys=has_extra_keys,
        has_malformed_fields=has_malformed_fields,
    )


def _brand_fault(embed: EmbedData, expected: ExpectedBrand) -> str | None:
    if embed.color is None or not (0 <= embed.color <= 0xFFFFFF):
        return "colour is missing or invalid"
    if embed.color != expected.color:
        return f"colour is {embed.color}, expected {expected.color}"
    if embed.footer is None:
        return "footer is missing"
    if embed.footer.text != expected.footer_text:
        return "footer text does not match"
    if embed.footer.icon_url != expected.icon_url:
        return "footer icon url does not match"
    if embed.has_author:
        return "embed has an unexpected author"
    return None


def load_journey_map(path: Path = DEFAULT_MAP_PATH) -> JourneyMap:
    raw_data = _read_bounded_json(path, "journey map")
    if not isinstance(raw_data, script_intake.JsonObject):
        raise Refused("refusing: journey map schema_version must be 1")
    schema_version = script_intake.optional_value(raw_data, "schema_version")
    if isinstance(schema_version, bool) or not isinstance(schema_version, int) or schema_version != 1:
        raise Refused("refusing: journey map schema_version must be 1")

    actor_obj = script_intake.optional_value(raw_data, "actor")
    if not isinstance(actor_obj, script_intake.JsonObject):
        raise Refused("refusing: journey map actor must be an object")
    actor_role = _require_safe_identifier(
        script_intake.optional_value(actor_obj, "role"), "journey map actor.role"
    )
    perms = script_intake.optional_value(actor_obj, "permissions_bitmask")
    if isinstance(perms, bool) or not isinstance(perms, int) or perms < 0:
        raise Refused("refusing: journey map actor.permissions_bitmask must be a non-negative integer")
    actor = JourneyActor(role=actor_role, permissions_bitmask=perms)

    fences_cfg = script_intake.optional_value(raw_data, "fences")
    if not isinstance(fences_cfg, script_intake.JsonObject):
        raise Refused("refusing: journey map fences must be an object")
    staging_guild_id = script_intake.optional_value(fences_cfg, "staging_guild_id")
    staging_application_id = script_intake.optional_value(fences_cfg, "staging_application_id")
    forbidden_live_guild_id = script_intake.optional_value(fences_cfg, "forbidden_live_guild_id")
    if (
        staging_guild_id != fenced.STAGING_GUILD_ID
        or staging_application_id != fenced.STAGING_APPLICATION_ID
        or forbidden_live_guild_id != fenced.LIVE_GUILD_ID
    ):
        raise Refused("refusing: journey map fences disagree with canonical staging constants")
    fences = JourneyFences(
        staging_guild_id=fenced.STAGING_GUILD_ID,
        staging_application_id=fenced.STAGING_APPLICATION_ID,
        forbidden_live_guild_id=fenced.LIVE_GUILD_ID,
    )

    forbidden = script_intake.optional_value(raw_data, "forbidden_output")
    if not isinstance(forbidden, script_intake.JsonObject):
        raise Refused("refusing: journey map forbidden_output must be an object")
    forbidden_substrings = _require_string_list(
        script_intake.optional_value(forbidden, "substrings"),
        "journey map forbidden_output.substrings",
    )

    steps_raw = script_intake.optional_value(raw_data, "steps")
    if not isinstance(steps_raw, list) or len(steps_raw) != 2:
        raise Refused("refusing: journey map must define exactly two steps")
    help_step_raw, follow_step_raw = steps_raw[0], steps_raw[1]
    if not isinstance(help_step_raw, script_intake.JsonObject) or not isinstance(
        follow_step_raw, script_intake.JsonObject
    ):
        raise Refused("refusing: journey map steps must be objects")

    help_step_id = _require_safe_identifier(
        script_intake.optional_value(help_step_raw, "step_id"), "journey map steps[0].step_id"
    )
    follow_step_id = _require_safe_identifier(
        script_intake.optional_value(follow_step_raw, "step_id"), "journey map steps[1].step_id"
    )
    help_cmd = script_intake.optional_value(help_step_raw, "command")
    follow_cmd = script_intake.optional_value(follow_step_raw, "command")
    if not isinstance(help_cmd, str) or not SAFE_COMMAND_RE.fullmatch(help_cmd):
        raise Refused("refusing: journey map steps[0].command is invalid")
    if not isinstance(follow_cmd, str) or not SAFE_COMMAND_RE.fullmatch(follow_cmd):
        raise Refused("refusing: journey map steps[1].command is invalid")

    help_reply_raw = script_intake.optional_value(help_step_raw, "expected_reply")
    if not isinstance(help_reply_raw, script_intake.JsonObject):
        raise Refused("refusing: journey map steps[0].expected_reply must be an object")
    help_reply_count = script_intake.optional_value(help_reply_raw, "reply_count")
    help_ephemeral = script_intake.optional_value(help_reply_raw, "ephemeral")
    help_mentions_suppressed = script_intake.optional_value(help_reply_raw, "mentions_suppressed")
    if (
        isinstance(help_reply_count, bool)
        or not isinstance(help_reply_count, int)
        or help_reply_count != 1
        or not isinstance(help_ephemeral, bool)
        or not isinstance(help_mentions_suppressed, bool)
    ):
        raise Refused("refusing: journey map steps[0].expected_reply flags are invalid")
    help_req_content = _require_string_list(
        script_intake.optional_value(help_reply_raw, "required_content_substrings"),
        "journey map steps[0].expected_reply.required_content_substrings",
    )
    help_req_desc = _require_string_list(
        script_intake.optional_value(help_reply_raw, "required_description_substrings"),
        "journey map steps[0].expected_reply.required_description_substrings",
    )
    lists_followup = script_intake.optional_value(help_reply_raw, "lists_followup_command")
    if lists_followup != follow_cmd:
        raise Refused("refusing: journey map lists_followup_command disagrees with steps[1].command")

    brand_raw = script_intake.optional_value(help_reply_raw, "embed_brand")
    if not isinstance(brand_raw, script_intake.JsonObject):
        raise Refused("refusing: journey map embed_brand must be an object")
    color = script_intake.optional_value(brand_raw, "color")
    title = script_intake.optional_value(brand_raw, "title")
    footer_base = script_intake.optional_value(brand_raw, "footer_base")
    icon_url = script_intake.optional_value(brand_raw, "icon_url")
    if isinstance(color, bool) or not isinstance(color, int) or not (0 <= color <= 0xFFFFFF):
        raise Refused("refusing: journey map embed_brand.color is invalid")
    if not isinstance(title, str) or not title:
        raise Refused("refusing: journey map embed_brand.title is missing")
    if not isinstance(footer_base, str) or not footer_base:
        raise Refused("refusing: journey map embed_brand.footer_base is missing")
    if not isinstance(icon_url, str) or not icon_url.startswith("https://"):
        raise Refused("refusing: journey map embed_brand.icon_url must be https")
    embed_brand = EmbedBrand(
        color=color,
        title=title,
        footer_base=footer_base,
        icon_url=icon_url,
    )

    follow_reply_raw = script_intake.optional_value(follow_step_raw, "expected_reply")
    if not isinstance(follow_reply_raw, script_intake.JsonObject):
        raise Refused("refusing: journey map steps[1].expected_reply must be an object")
    follow_reply_count = script_intake.optional_value(follow_reply_raw, "reply_count")
    follow_ephemeral = script_intake.optional_value(follow_reply_raw, "ephemeral")
    follow_mentions_suppressed = script_intake.optional_value(
        follow_reply_raw, "mentions_suppressed"
    )
    if (
        isinstance(follow_reply_count, bool)
        or not isinstance(follow_reply_count, int)
        or follow_reply_count != 1
        or not isinstance(follow_ephemeral, bool)
        or not isinstance(follow_mentions_suppressed, bool)
    ):
        raise Refused("refusing: journey map steps[1].expected_reply flags are invalid")
    follow_req_content = _require_string_list(
        script_intake.optional_value(follow_reply_raw, "required_content_substrings"),
        "journey map steps[1].expected_reply.required_content_substrings",
    )

    reused_artifacts: tuple[str, ...] = ()
    if script_intake.has_field(raw_data, "reused_artifacts"):
        reused_artifacts = _require_string_list(
            script_intake.optional_value(raw_data, "reused_artifacts"),
            "journey map reused_artifacts",
            allow_empty=True,
        )

    return JourneyMap(
        schema_version=1,
        actor=actor,
        fences=fences,
        forbidden_substrings=forbidden_substrings,
        help_step=HelpStepSpec(
            step_id=help_step_id,
            command=help_cmd,
            expected_reply=HelpExpectedReply(
                reply_count=help_reply_count,
                ephemeral=help_ephemeral,
                mentions_suppressed=help_mentions_suppressed,
                required_content_substrings=help_req_content,
                required_description_substrings=help_req_desc,
                lists_followup_command=follow_cmd,
                embed_brand=embed_brand,
            ),
        ),
        followup_step=FollowupStepSpec(
            step_id=follow_step_id,
            command=follow_cmd,
            expected_reply=FollowupExpectedReply(
                reply_count=follow_reply_count,
                ephemeral=follow_ephemeral,
                mentions_suppressed=follow_mentions_suppressed,
                required_content_substrings=follow_req_content,
            ),
        ),
        reused_artifacts=reused_artifacts,
    )


def _parse_permission_bits(raw: object, label: str) -> int | None:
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
    if not isinstance(inv_doc, script_intake.JsonObject):
        raise Refused("refusing: surface inventory lacks command list")
    commands_raw = script_intake.optional_value(inv_doc, "commands")
    if not isinstance(commands_raw, list):
        raise Refused("refusing: surface inventory lacks command list")
    if not isinstance(pub_doc, script_intake.JsonObject):
        raise Refused("refusing: publish set lacks builtins_in_publish_order")
    builtins_raw = script_intake.optional_value(pub_doc, "builtins_in_publish_order")
    if not isinstance(builtins_raw, list):
        raise Refused("refusing: publish set lacks builtins_in_publish_order")

    published_names: set[str] = set()
    for item in builtins_raw:
        if not isinstance(item, str) or not item:
            raise Refused("refusing: publish set builtins_in_publish_order entries must be strings")
        published_names.add(item)

    specs: dict[str, CommandSpec] = {}
    for row in commands_raw:
        if not isinstance(row, script_intake.JsonObject):
            raise Refused("refusing: malformed command row in surface inventory")
        name = script_intake.optional_value(row, "name")
        if not isinstance(name, str):
            raise Refused("refusing: malformed command row in surface inventory")
        perms = _parse_permission_bits(
            script_intake.optional_value(row, "default_member_permissions"), name
        )
        specs[name] = CommandSpec(
            name=name,
            default_member_permissions=perms,
            published=name in published_names,
        )

    voice = script_intake.optional_value(pub_doc, "voice")
    if isinstance(voice, script_intake.JsonObject):
        assistant = script_intake.optional_value(voice, "assistant")
        if isinstance(assistant, script_intake.JsonObject):
            name = script_intake.optional_value(assistant, "name")
            if isinstance(name, str) and name not in specs:
                specs[name] = CommandSpec(
                    name=name,
                    default_member_permissions=_parse_permission_bits(
                        script_intake.optional_value(assistant, "default_member_permissions"),
                        name,
                    ),
                    published=False,
                )
    return specs


def _parse_allowed_mentions(
    raw: script_intake.JsonValue,
) -> tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...], bool]:
    if not isinstance(raw, script_intake.JsonObject):
        raise Refused("refusing: reply allowed_mentions must be an object")
    if not set(script_intake.field_names(raw)).issubset(ALLOWED_MENTIONS_KEYS):
        raise Refused("refusing: reply allowed_mentions contains unsupported keys")

    parse_raw = script_intake.optional_value(raw, "parse")
    if not isinstance(parse_raw, list):
        raise Refused("refusing: reply allowed_mentions.parse must be a list of strings")
    parse_items: list[str] = []
    for item in parse_raw:
        if not isinstance(item, str):
            raise Refused("refusing: reply allowed_mentions.parse must be a list of strings")
        parse_items.append(item)

    users_raw: script_intake.JsonValue = (
        script_intake.optional_value(raw, "users") if script_intake.has_field(raw, "users") else []
    )
    if not isinstance(users_raw, list):
        raise Refused("refusing: reply allowed_mentions.users must be a list of strings")
    users_items: list[str] = []
    for item in users_raw:
        if not isinstance(item, str):
            raise Refused("refusing: reply allowed_mentions.users must be a list of strings")
        users_items.append(item)

    roles_raw: script_intake.JsonValue = (
        script_intake.optional_value(raw, "roles") if script_intake.has_field(raw, "roles") else []
    )
    if not isinstance(roles_raw, list):
        raise Refused("refusing: reply allowed_mentions.roles must be a list of strings")
    roles_items: list[str] = []
    for item in roles_raw:
        if not isinstance(item, str):
            raise Refused("refusing: reply allowed_mentions.roles must be a list of strings")
        roles_items.append(item)

    replied_user: script_intake.JsonValue = (
        script_intake.optional_value(raw, "replied_user")
        if script_intake.has_field(raw, "replied_user")
        else False
    )
    if not isinstance(replied_user, bool):
        raise Refused("refusing: reply allowed_mentions.replied_user must be a boolean")
    return tuple(parse_items), tuple(users_items), tuple(roles_items), replied_user


def parse_transcript(
    data: script_intake.JsonValue,
    *,
    forbidden_substrings: Sequence[str] | None = None,
) -> JourneyTranscript:
    forbidden = tuple(forbidden_substrings or ())
    if not isinstance(data, script_intake.JsonObject):
        raise Refused("refusing: transcript must be a JSON object")
    schema_version = script_intake.optional_value(data, "schema_version")
    if isinstance(schema_version, bool) or not isinstance(schema_version, int) or schema_version != 1:
        raise Refused("refusing: transcript schema_version must be 1")
    mode = script_intake.optional_value(data, "mode")
    if not isinstance(mode, str) or mode != "offline-replay":
        raise Refused("refusing: replay runner accepts only mode='offline-replay'")
    build_sha = script_intake.optional_value(data, "build_sha")
    if not isinstance(build_sha, str) or not SHA_RE.fullmatch(build_sha):
        raise Refused("refusing: transcript build_sha must be 40 lowercase hex characters")
    guild_id = _check_guild_fence(script_intake.optional_value(data, "guild_id"))
    app_id = script_intake.optional_value(data, "application_id")
    if app_id != fenced.STAGING_APPLICATION_ID:
        raise Refused("refusing: application_id is not the TWO Staging application")

    actor_raw = script_intake.optional_value(data, "actor")
    if not isinstance(actor_raw, script_intake.JsonObject):
        raise Refused("refusing: transcript actor must be an object")
    alias = _require_safe_identifier(
        script_intake.optional_value(actor_raw, "alias"), "transcript actor alias", forbidden
    )
    role = _require_safe_identifier(
        script_intake.optional_value(actor_raw, "role"), "transcript actor role", forbidden
    )
    perms = script_intake.optional_value(actor_raw, "permissions_bitmask")
    if isinstance(perms, bool) or not isinstance(perms, int) or perms < 0:
        raise Refused("refusing: transcript actor permissions_bitmask must be a non-negative integer")
    actor = ActorProfile(alias=alias, role=role, permissions_bitmask=perms)

    steps_raw = script_intake.optional_value(data, "steps")
    if not isinstance(steps_raw, list) or len(steps_raw) != 2:
        raise Refused("refusing: transcript must contain exactly two steps")

    steps: list[StepTrace] = []
    for raw_step in steps_raw:
        if not isinstance(raw_step, script_intake.JsonObject):
            raise Refused("refusing: transcript step must be an object")
        step_id = _require_safe_identifier(
            script_intake.optional_value(raw_step, "step_id"), "transcript step_id", forbidden
        )
        raw_command = script_intake.optional_value(raw_step, "command")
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
        duration_ms = script_intake.optional_value(raw_step, "duration_ms")
        replies_raw = script_intake.optional_value(raw_step, "replies")
        if isinstance(duration_ms, bool) or not isinstance(duration_ms, int) or duration_ms < 0:
            raise Refused("refusing: transcript duration_ms must be a non-negative integer")
        if not isinstance(replies_raw, list):
            raise Refused("refusing: transcript replies must be a list")

        replies: list[RecordedReply] = []
        for raw_reply in replies_raw:
            if not isinstance(raw_reply, script_intake.JsonObject):
                raise Refused("refusing: each reply must be a JSON object")
            ephemeral = script_intake.optional_value(raw_reply, "ephemeral")
            if not isinstance(ephemeral, bool):
                raise Refused("refusing: reply ephemeral must be a boolean")
            parse_list, users_list, roles_list, replied_user = _parse_allowed_mentions(
                script_intake.optional_value(raw_reply, "allowed_mentions")
            )
            content: script_intake.JsonValue = (
                script_intake.optional_value(raw_reply, "content")
                if script_intake.has_field(raw_reply, "content")
                else ""
            )
            if not isinstance(content, str):
                raise Refused("refusing: reply content must be a string")
            embeds_raw: script_intake.JsonValue = (
                script_intake.optional_value(raw_reply, "embeds")
                if script_intake.has_field(raw_reply, "embeds")
                else []
            )
            if not isinstance(embeds_raw, list):
                raise Refused("refusing: reply embeds must be a list of objects")
            embeds: list[EmbedData] = []
            for raw_embed in embeds_raw:
                if not isinstance(raw_embed, script_intake.JsonObject):
                    raise Refused("refusing: reply embeds must be a list of objects")
                embeds.append(_parse_embed(raw_embed))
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
        application_id=fenced.STAGING_APPLICATION_ID,
        actor=actor,
        steps=(steps[0], steps[1]),
    )


def _reply_visible_text(reply: RecordedReply) -> list[str]:
    parts = [reply.content]
    for embed in reply.embeds:
        if embed.title is not None:
            parts.append(embed.title)
        if embed.description is not None:
            parts.append(embed.description)
        if embed.footer is not None and embed.footer.text is not None:
            parts.append(embed.footer.text)
        for field in embed.fields:
            if field.name is not None:
                parts.append(field.name)
            if field.value is not None:
                parts.append(field.value)
    return parts


def _reply_text_segments(reply: RecordedReply) -> list[str]:
    parts = [reply.content]
    for embed in reply.embeds:
        parts.extend(embed.all_strings)
    return parts


def _has_usable_body(reply: RecordedReply) -> bool:
    return any(part.strip() for part in _reply_visible_text(reply))


def _text_has_forbidden(text: str, forbidden_substrings: Sequence[str]) -> bool:
    if any(needle in text for needle in forbidden_substrings):
        return True
    if DISCORD_MENTION_RE.search(text) or SNOWFLAKE_SUBSTRING_RE.search(text):
        return True
    if DISCORD_BOT_AUTH_RE.search(text) or DISCORD_DOTTED_TOKEN_RE.search(text):
        return True
    return any(marker.search(text) for marker in check_run_record.SECRET_MARKERS)


def _contains_forbidden(reply: RecordedReply, forbidden_substrings: Sequence[str]) -> bool:
    combined = "\n".join(_reply_text_segments(reply))
    return _text_has_forbidden(combined, forbidden_substrings)


def _total_xp_for_level(level: int) -> int:
    return 5 * level * (2 * level * level + 27 * level + 91) // 6


def _valid_rank_reply(reply: RecordedReply) -> bool:
    lines = reply.content.split("\n", 3)
    if reply.embeds or len(lines) != 3 or len(lines[0]) > RANK_DISPLAY_NAME_LIMIT + 4:
        return False
    name = RANK_NAME_RE.fullmatch(lines[0])
    if not name or not name["name"].strip() or re.search(r"<(?:[@#:/]|a:|t:|id:)", lines[0]):
        return False

    result = RANK_LEVEL_RE.fullmatch(lines[1])
    total = re.match(r"XP \*\*([0-9][0-9,]{0,20})\*\*", lines[2])
    if not result or not total:
        return False
    level = int(result["level"])
    xp = int(total[1].replace(",", ""))
    if result["rank"] is None:
        if xp != 0:
            return False
    elif not int(result["rank"]) <= int(result["count"]) < 2**64:
        return False

    floor = _total_xp_for_level(level)
    next_floor = _total_xp_for_level(level + 1)
    if xp > MAX_STORED_XP or not floor <= xp < next_floor:
        return False
    return lines[2] == (
        f"XP **{xp:,}** · {xp - floor:,}/{next_floor - floor:,} this level · "
        f"**{next_floor - xp:,}** to level {level + 1}"
    )


def _valid_help_footer(footer_text: str | None, footer_base: str) -> str | None:
    if footer_text == footer_base:
        return footer_base
    if footer_text is None:
        return None
    match = PAGED_FOOTER_RE.fullmatch(footer_text)
    if match is None:
        return None
    page, count = int(match.group(1)), int(match.group(2))
    if page == 1 and 2 <= count <= MAX_HELP_PAGES:
        return footer_text
    return None


@dataclass(frozen=True)
class ExtractedCommandToken:
    name: str
    malformed: bool
    plain_slash_listing: bool


def _strip_balanced_markdown_underscores(raw_name: str, lead_count: int) -> str:
    if lead_count <= 0:
        return raw_name
    trimmed = raw_name
    stripped = 0
    while stripped < lead_count and trimmed.endswith("_"):
        backslashes = 0
        idx = len(trimmed) - 2
        while idx >= 0 and trimmed[idx] == "\\":
            backslashes += 1
            idx -= 1
        if backslashes % 2 == 1:
            break
        trimmed = trimmed[:-1]
        stripped += 1
    return trimmed if trimmed else raw_name


def _extract_command_tokens(text: str) -> tuple[ExtractedCommandToken, ...]:
    scrubbed = HTTP_URL_RE.sub(" ", text)
    tokens: list[ExtractedCommandToken] = []
    for match in COMMAND_TOKEN_RE.finditer(scrubbed):
        lead = match.group("lead")
        slashes = match.group("slashes")
        raw_name = match.group("name")
        cleaned = _strip_balanced_markdown_underscores(raw_name, len(lead)).replace("\\_", "_")
        tokens.append(
            ExtractedCommandToken(
                name=cleaned,
                malformed=len(slashes) > 1,
                plain_slash_listing=len(lead) == 0 and len(slashes) == 1,
            )
        )
    return tuple(tokens)


def _parse_canonical_command_line(line: str) -> tuple[str, ...] | None:
    if not line:
        return None
    names: list[str] = []
    for item in line.split(" · "):
        match = CANONICAL_COMMAND_ITEM_RE.fullmatch(item)
        if match is None:
            return None
        names.append(match.group("name").replace("\\_", "_"))
    return tuple(names)


def _resolve_help_group(field_name: str) -> tuple[HelpGroupSpec, bool] | None:
    if field_name.endswith(" (continued)"):
        base_title = field_name.removesuffix(" (continued)")
        spec = HELP_GROUP_SPECS.get(base_title)
        return (spec, True) if spec is not None else None
    spec = HELP_GROUP_SPECS.get(field_name)
    return (spec, False) if spec is not None else None


def _description_matches_page1_grammar(
    description: str,
    inventory: dict[str, CommandSpec],
    mapped_actor: ActorProfile,
) -> bool:
    if "\r" in description:
        return False
    lines = description.split("\n")
    if len(lines) not in (4, 5):
        return False
    heading_match = HELP_HEADING_RE.fullmatch(lines[0])
    if heading_match is None:
        return False
    live_count = int(heading_match.group(1))
    if not (1 <= live_count <= MAX_GUILD_COMMANDS):
        return False
    if lines[1] != HELP_CLOSING_NOTE or lines[2] != "" or lines[3] != HELP_TASK_RANK_LINE:
        return False
    if len(lines) == 5:
        if lines[4] != HELP_TASK_VOICE_NAME_LINE:
            return False
        name_spec = inventory.get("name")
        anchor_spec = inventory.get("textchannels")
        if (
            name_spec is None
            or not name_spec.published
            or not actor_can_use(mapped_actor, name_spec)
            or anchor_spec is None
            or not anchor_spec.published
            or anchor_spec.default_member_permissions != 16
        ):
            return False
    return True


def _validate_member_command_tokens(
    tokens: Sequence[ExtractedCommandToken],
    inventory: dict[str, CommandSpec],
    mapped_actor: ActorProfile,
    violations: list[ViolationCode],
) -> None:
    for token in tokens:
        if token.malformed:
            violations.append(ViolationCode.COMMAND_NOT_PUBLISHED)
        spec = inventory.get(token.name)
        if spec is None or not spec.published:
            violations.append(ViolationCode.COMMAND_NOT_PUBLISHED)
        elif not actor_can_use(mapped_actor, spec):
            violations.append(ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE)


def _validate_gated_command_tokens(
    tokens: Sequence[ExtractedCommandToken],
    required_permissions: int,
    inventory: dict[str, CommandSpec],
    violations: list[ViolationCode],
) -> None:
    for token in tokens:
        if token.malformed:
            violations.append(ViolationCode.COMMAND_NOT_PUBLISHED)
        gated_spec = inventory.get(token.name)
        if gated_spec is None or not gated_spec.published:
            violations.append(ViolationCode.COMMAND_NOT_PUBLISHED)
        elif gated_spec.default_member_permissions != required_permissions:
            violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        elif not token.plain_slash_listing:
            violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)


def _validate_help_field(
    field: EmbedField,
    seen_groups: set[str],
    inventory: dict[str, CommandSpec],
    mapped_actor: ActorProfile,
    violations: list[ViolationCode],
) -> tuple[str, ...]:
    if not field.name or not field.value:
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        if field.name:
            _validate_member_command_tokens(
                _extract_command_tokens(field.name), inventory, mapped_actor, violations
            )
        if field.value:
            _validate_member_command_tokens(
                _extract_command_tokens(field.value), inventory, mapped_actor, violations
            )
        return ()

    resolved = _resolve_help_group(field.name)
    if resolved is None:
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        _validate_member_command_tokens(
            _extract_command_tokens(field.name), inventory, mapped_actor, violations
        )
        first_line, has_newline, rest = field.value.partition("\n")
        required_bits = (
            GATED_FIELD_HEADERS.get(first_line)
            if has_newline and "\r" not in field.value
            else None
        )
        if required_bits is not None:
            _validate_gated_command_tokens(
                _extract_command_tokens(rest), required_bits, inventory, violations
            )
        else:
            _validate_member_command_tokens(
                _extract_command_tokens(field.value), inventory, mapped_actor, violations
            )
        return ()

    group_spec, is_continued = resolved
    field_ok = True
    if is_continued:
        if group_spec.title not in seen_groups:
            violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
            field_ok = False
    else:
        if group_spec.title in seen_groups:
            violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
            field_ok = False
        seen_groups.add(group_spec.title)

    if "\r" in field.value:
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        _validate_member_command_tokens(
            _extract_command_tokens(field.value), inventory, mapped_actor, violations
        )
        return ()

    lines = field.value.split("\n")
    if group_spec.required_header is not None and group_spec.required_permissions is not None:
        if len(lines) != 2 or lines[0] != group_spec.required_header:
            violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
            fallback_bits = GATED_FIELD_HEADERS.get(lines[0]) if len(lines) >= 2 else None
            if fallback_bits is not None:
                _validate_gated_command_tokens(
                    _extract_command_tokens("\n".join(lines[1:])),
                    fallback_bits,
                    inventory,
                    violations,
                )
            else:
                _validate_member_command_tokens(
                    _extract_command_tokens(field.value), inventory, mapped_actor, violations
                )
            return ()
        names = _parse_canonical_command_line(lines[1])
        if names is None:
            violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
            _validate_gated_command_tokens(
                _extract_command_tokens(lines[1]),
                group_spec.required_permissions,
                inventory,
                violations,
            )
            return ()
        if len(set(names)) != len(names):
            violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        for name in names:
            cmd_spec = inventory.get(name)
            if cmd_spec is None or not cmd_spec.published:
                violations.append(ViolationCode.COMMAND_NOT_PUBLISHED)
            elif cmd_spec.default_member_permissions != group_spec.required_permissions:
                violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
            elif group_spec.commands is not None and name not in group_spec.commands:
                violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        return ()

    names = _parse_canonical_command_line(lines[0])
    if names is None:
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        _validate_member_command_tokens(
            _extract_command_tokens(field.value), inventory, mapped_actor, violations
        )
        return ()

    trailing = tuple(lines[1:])
    trailing_ok = not trailing or (
        bool(group_spec.allowed_notes)
        and (
            group_spec.note_anchor_command is None
            or group_spec.note_anchor_command in names
        )
        and trailing in (group_spec.allowed_notes[:1], group_spec.allowed_notes)
    )
    if not trailing_ok:
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        _validate_member_command_tokens(
            _extract_command_tokens("\n".join(trailing)), inventory, mapped_actor, violations
        )

    commands_ok = True
    if len(set(names)) != len(names):
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        commands_ok = False
    for name in names:
        cmd_spec = inventory.get(name)
        if cmd_spec is None or not cmd_spec.published:
            violations.append(ViolationCode.COMMAND_NOT_PUBLISHED)
            commands_ok = False
        elif not actor_can_use(mapped_actor, cmd_spec):
            violations.append(ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE)
            commands_ok = False
        elif group_spec.commands is not None and name not in group_spec.commands:
            violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
            commands_ok = False
        elif group_spec.commands is None and name in UNANCHORED_BUILTIN_COMMANDS:
            violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
            commands_ok = False

    return names if field_ok and trailing_ok and commands_ok else ()


def _mapped_actor(journey_map: JourneyMap) -> ActorProfile:
    return ActorProfile(
        alias="mapped-member",
        role=journey_map.actor.role,
        permissions_bitmask=journey_map.actor.permissions_bitmask,
    )


def _validate_help_embed(
    embed: EmbedData,
    journey_map: JourneyMap,
    inventory: dict[str, CommandSpec],
    mapped_actor: ActorProfile,
    forbidden_substrings: Sequence[str],
) -> tuple[frozenset[str], list[ViolationCode]]:
    help_contract = journey_map.help_step.expected_reply
    brand = help_contract.embed_brand
    violations: list[ViolationCode] = []

    footer_text = embed.footer.text if embed.footer is not None else None
    valid_footer = _valid_help_footer(footer_text, brand.footer_base)
    expected_brand = ExpectedBrand(
        color=brand.color,
        footer_text=valid_footer or brand.footer_base,
        icon_url=brand.icon_url,
    )
    if valid_footer is None or _brand_fault(embed, expected_brand) is not None:
        violations.append(ViolationCode.HELP_BRAND_MISMATCH)
    if embed.title != brand.title:
        violations.append(ViolationCode.HELP_BRAND_MISMATCH)
    if embed.has_extra_keys or embed.has_malformed_fields:
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
    if embed.description is None or any(
        snippet not in embed.description
        for snippet in help_contract.required_description_substrings
    ):
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
    elif not _description_matches_page1_grammar(embed.description, inventory, mapped_actor):
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
    if embed.description is not None:
        _validate_member_command_tokens(
            _extract_command_tokens(embed.description),
            inventory,
            mapped_actor,
            violations,
        )

    if _text_has_forbidden("\n".join(embed.all_strings), forbidden_substrings):
        violations.append(ViolationCode.FORBIDDEN_OUTPUT)

    if not (1 <= len(embed.fields) <= MAX_EMBED_FIELDS):
        violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)

    seen_groups: set[str] = set()
    listed_for_everyone: set[str] = set()
    for field in embed.fields:
        listed_for_everyone.update(
            _validate_help_field(field, seen_groups, inventory, mapped_actor, violations)
        )

    return frozenset(listed_for_everyone), list(_dedupe_codes(violations))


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
    forbidden_substrings: Sequence[str],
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
    journey_map: JourneyMap,
    inventory: dict[str, CommandSpec],
    transcript: JourneyTranscript,
) -> ReplayReport:
    started = time.monotonic()
    forbidden_substrings = journey_map.forbidden_substrings
    mapped_actor = _mapped_actor(journey_map)
    mapped_role = mapped_actor.role
    mapped_perms = mapped_actor.permissions_bitmask
    actor_matches = (
        transcript.actor.role == mapped_role
        and transcript.actor.permissions_bitmask == mapped_perms
    )

    mapped_help_step = journey_map.help_step
    mapped_follow_step = journey_map.followup_step
    help_contract = mapped_help_step.expected_reply
    followup_contract = mapped_follow_step.expected_reply
    help_step, followup_step = transcript.steps

    help_violations: list[ViolationCode] = []
    listed_for_everyone: frozenset[str] = frozenset()
    if not actor_matches:
        help_violations.append(ViolationCode.ACTOR_MISMATCH)
    if (
        help_step.step_id != mapped_help_step.step_id
        or help_step.command != mapped_help_step.command
    ):
        help_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
    help_reply, env_violations = _check_reply_envelope(
        help_step.replies,
        expect_ephemeral=help_contract.ephemeral,
        expect_mentions_suppressed=help_contract.mentions_suppressed,
        forbidden_substrings=forbidden_substrings,
    )
    help_violations.extend(env_violations)

    if help_reply is not None and ViolationCode.EMPTY_RESPONSE not in help_violations:
        if help_reply.content != EXPECTED_HELP_REPLY_CONTENT:
            help_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        for snippet in help_contract.required_content_substrings:
            if snippet not in help_reply.content:
                help_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        _validate_member_command_tokens(
            _extract_command_tokens(help_reply.content),
            inventory,
            mapped_actor,
            help_violations,
        )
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
        step_id=mapped_help_step.step_id,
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
        followup_step.step_id != mapped_follow_step.step_id
        or followup_step.command != mapped_follow_step.command
    ):
        follow_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)

    spec = inventory.get(followup_step.command)
    if spec is None or not spec.published:
        follow_violations.append(ViolationCode.COMMAND_NOT_PUBLISHED)
    else:
        if not actor_can_use(mapped_actor, spec):
            follow_violations.append(ViolationCode.COMMAND_UNAVAILABLE_TO_ROLE)
        if followup_step.command == mapped_help_step.command:
            follow_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)
        elif followup_step.command not in listed_for_everyone:
            follow_violations.append(ViolationCode.FOLLOWUP_NOT_LISTED_IN_HELP)

    follow_reply, follow_env_violations = _check_reply_envelope(
        followup_step.replies,
        expect_ephemeral=followup_contract.ephemeral,
        expect_mentions_suppressed=followup_contract.mentions_suppressed,
        forbidden_substrings=forbidden_substrings,
    )
    follow_violations.extend(follow_env_violations)

    if follow_reply is not None and ViolationCode.EMPTY_RESPONSE not in follow_violations:
        if not _valid_rank_reply(follow_reply) or any(
            snippet not in follow_reply.content
            for snippet in followup_contract.required_content_substrings
        ):
            follow_violations.append(ViolationCode.REPLY_SHAPE_MISMATCH)

    follow_codes = _dedupe_codes(follow_violations)
    follow_cmd_label = _safe_command_label(followup_step.command, inventory)
    follow_outcome = StepOutcome(
        step_id=mapped_follow_step.step_id,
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


def _load_rust_payload_bundle(path: Path) -> RustPayloadBundle:
    raw = _read_bounded_bytes(
        path,
        embed_smoke.PAYLOAD_CAP,
        "refusing: payload file unreadable",
        "refusing: payload file over the size cap",
    )
    try:
        payloads = script_intake.parse_json(raw, max_depth=64)
    except (ValueError, UnicodeDecodeError, RecursionError):
        raise Refused("refusing: payload file is not valid bounded JSON") from None
    if (
        not isinstance(payloads, script_intake.JsonObject)
        or script_intake.optional_value(payloads, "schema") != embed_smoke.SCHEMA
    ):
        raise Refused("refusing: payload schema is not " + embed_smoke.SCHEMA)

    expected_obj = script_intake.optional_value(payloads, "expected")
    embeds_obj = script_intake.optional_value(payloads, "embeds")
    if not isinstance(expected_obj, script_intake.JsonObject) or not isinstance(
        embeds_obj, script_intake.JsonObject
    ):
        raise Refused("refusing: payload carries no expectations or embeds")

    expected_keys = set(script_intake.field_names(expected_obj))
    embed_keys = set(script_intake.field_names(embeds_obj))
    if expected_keys != embed_keys or embed_keys != set(embed_smoke.EMBED_KEYS):
        raise Refused("refusing: payload does not match the required embed inventory")

    expected_out: dict[str, ExpectedBrand] = {}
    embeds_out: dict[str, EmbedData] = {}
    for key in embed_smoke.EMBED_KEYS:
        brand_raw = script_intake.optional_value(expected_obj, key)
        if not isinstance(brand_raw, script_intake.JsonObject) or not script_intake.has_field(
            brand_raw, "icon_url"
        ):
            raise Refused(f"refusing: payload expectations for {key} are incomplete")
        color = script_intake.optional_value(brand_raw, "color")
        footer_text = script_intake.optional_value(brand_raw, "footer_text")
        icon_url = script_intake.optional_value(brand_raw, "icon_url")
        if isinstance(color, bool) or not isinstance(color, int) or not (0 <= color <= 0xFFFFFF):
            raise Refused(f"refusing: payload expected colour for {key} is not a Discord colour")
        if not isinstance(footer_text, str) or not footer_text:
            raise Refused(f"refusing: payload expected footer text for {key} is missing")
        parsed_icon: str | None
        if key in embed_smoke.TEXT_ONLY_FOOTER_KEYS:
            if icon_url is not None:
                raise Refused(f"refusing: payload footer for {key} must be text-only")
            parsed_icon = None
        else:
            if not isinstance(icon_url, str) or not icon_url.startswith("https://"):
                raise Refused(f"refusing: payload expected icon url for {key} is not https")
            parsed_icon = icon_url

        expected_brand = ExpectedBrand(
            color=color,
            footer_text=footer_text,
            icon_url=parsed_icon,
        )
        embed_raw = script_intake.optional_value(embeds_obj, key)
        if not isinstance(embed_raw, script_intake.JsonObject):
            raise Refused(f"refusing: payload embed {key} already misses the brand")
        embed = _parse_embed(embed_raw)
        if _brand_fault(embed, expected_brand) is not None:
            raise Refused(f"refusing: payload embed {key} already misses the brand")
        if not embed.description:
            raise Refused(f"refusing: payload embed {key} has no description")
        expected_out[key] = expected_brand
        embeds_out[key] = embed
    return RustPayloadBundle(expected=expected_out, embeds=embeds_out)


def verify_rust_payload_bundle(
    payload_path: Path,
    journey_map: JourneyMap,
    inventory: dict[str, CommandSpec] | None = None,
) -> None:
    bundle = _load_rust_payload_bundle(payload_path)
    resolved_inventory = inventory if inventory is not None else load_inventory()
    help_contract = journey_map.help_step.expected_reply
    brand = help_contract.embed_brand
    help_embed = bundle.embeds["help"]
    help_expected = bundle.expected["help"]
    if help_expected.color != brand.color or help_expected.icon_url != brand.icon_url:
        raise Refused("refusing: Rust payload bundle brand expectations disagree with journey map")
    if _valid_help_footer(help_expected.footer_text, brand.footer_base) is None:
        raise Refused("refusing: Rust payload bundle help footer disagrees with journey map")
    if help_embed.title != brand.title:
        raise Refused("refusing: Rust payload bundle help title disagrees with journey map")
    if help_embed.description is None or any(
        snippet not in help_embed.description
        for snippet in help_contract.required_description_substrings
    ):
        raise Refused("refusing: Rust payload bundle help description disagrees with journey map")

    mapped_actor = _mapped_actor(journey_map)
    listed_for_everyone, violations = _validate_help_embed(
        help_embed,
        journey_map,
        resolved_inventory,
        mapped_actor,
        journey_map.forbidden_substrings,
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
    if help_contract.lists_followup_command not in listed_for_everyone:
        raise Refused("refusing: Rust payload bundle help embed does not list follow-up command")
    if violations:
        raise Refused("refusing: Rust payload bundle help embed failed journey contract")


def _assert_redacted_evidence(
    evidence: ReplayEvidenceRecord,
    forbidden_substrings: Sequence[str],
) -> None:
    scrubbed: dict[str, object] = {
        key: value for key, value in evidence.items() if key != "build_sha"
    }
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
) -> tuple[ReplayReport, tuple[str, ...]]:
    started = time.monotonic()
    forbidden: tuple[str, ...] = ()
    try:
        journey_map = load_journey_map(map_path)
        forbidden = journey_map.forbidden_substrings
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
    args = parser.parse_args(argv, namespace=_CliArgs())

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
