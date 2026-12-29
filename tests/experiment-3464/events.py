"""Made-up Discord events: one case for each event type the bot can receive.

A case has the events that set the scene, the event under test, and `again`:
what Discord sends when the same thing really happens a second time.
"""

from collections.abc import Callable, Sequence
from typing import NotRequired, Protocol, TypedDict, Unpack
from replay_data import Event, Payload, World
import json
import time
from dataclasses import dataclass, field

from fake_discord import command_id

DISCORD_EPOCH = 1_420_070_400_000
GUILD = "1545644954272137297"
APP = "1469137636663758888"
SHARED = {name: str(1_600_000_000_000_000_000 + index) for index, name in enumerate(
    ("general", "voice", "voice_two", "lobby", "generator", "category", "goodbye", "landing", "sticky", "command",
     "panel", "looking", "ticket_category", "ticket_panel", "owner", "staff_role", "member_role", "reaction_role",
     "button_role", "level_role", "panel_message", "ticket_message", "button_message", "automod", "stage", "audit"), 1)}
BOT_USER: Payload = {"id": APP, "username": "fixture-bot", "discriminator": "0", "avatar": None, "bot": True,
            "global_name": None, "mfa_enabled": True, "verified": True, "email": None, "flags": 0,
            "accent_color": None, "banner": None}


class New(Protocol):
    def __call__(self, label: str, resident: bool = False) -> str: ...


class Options(TypedDict, total=False):
    note: str
    hold: bool
    last: bool


class Scenario(Options):
    event: Event
    before: NotRequired[list[Event]]
    again: NotRequired[list[Event]]


@dataclass
class Case:
    name: str
    event: Event
    before: list[Event] = field(default_factory=list)
    again: list[Event] = field(default_factory=list)
    note: str = ""
    hold: bool = False  # send the event only after a full minute, so voice time earns XP
    last: bool = False  # send after every other case, because it stops other Discord calls for a minute


def iso(ms: int):
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(ms // 1000)) + f".{ms % 1000:03d}000+00:00"


class Ids:
    """Snowflakes from this minute, so age checks pass. The low bits name the case."""

    def __init__(self, now_ms: int):
        self.base = (now_ms - DISCORD_EPOCH) << 22
        self.names: dict[str, str] = {}

    def make(self, case: int, index: int, label: str):
        value = str(self.base + case * 1000 + index)
        self.names[value] = f"{case:03d}.{label}"
        return value


def user(uid: str, bot=False) -> Payload:
    return {"id": uid, "username": f"u{uid[-5:]}", "discriminator": "0", "avatar": None, "global_name": None,
            "bot": bot, "public_flags": 0}


def role(rid: str, name="role", permissions="0", position=1, color=0) -> Payload:
    return {"id": rid, "name": name, "color": color, "colors": {"primary_color": color, "secondary_color": None,
            "tertiary_color": None}, "hoist": False, "icon": None, "unicode_emoji": None, "position": position,
            "permissions": permissions, "managed": False, "mentionable": False, "flags": 0}


def channel(cid: str, kind=0, name="channel", **extra: object) -> Payload:
    return {"id": cid, "guild_id": GUILD, "type": kind, "name": name, "position": 1, "permission_overwrites": [],
            "nsfw": False, "parent_id": None, "topic": None, **extra}


def build(now_ms: int) -> tuple[World, list[Case], dict[str, str]]:
    ids = Ids(now_ms)
    now, s = now_ms, SHARED
    cases: list[Case] = []
    members: list[Payload] = []
    old_join = iso(now - 90 * 86_400_000)

    def member(uid: str, joined=old_join, roles: Sequence[str] = (), **extra: object) -> Payload:
        return {"user": user(uid), "nick": None, "avatar": None, "roles": list(roles), "joined_at": joined,
                "premium_since": None, "deaf": False, "mute": False, "flags": 0, "pending": False,
                "communication_disabled_until": None, **extra}

    def partial(m: Payload):
        return {k: v for k, v in m.items() if k != "user"}

    def message(mid: str, author: str, where: str, content: str, at: int, **extra: object) -> Payload:
        return {"id": mid, "channel_id": where, "guild_id": GUILD, "author": user(author),
                "member": partial(member(author)), "content": content, "timestamp": iso(at), "edited_timestamp": None,
                "tts": False, "mention_everyone": False, "mentions": [], "mention_roles": [], "attachments": [],
                "embeds": [], "pinned": False, "type": 0, "flags": 0, "components": [], **extra}

    def voice(uid: str, where: str | None, session: str, **extra: object) -> Payload:
        return {"guild_id": GUILD, "channel_id": where, "user_id": uid, "member": member(uid), "session_id": session,
                "deaf": False, "mute": False, "self_deaf": False, "self_mute": False, "self_video": False,
                "self_stream": False, "suppress": False, "request_to_speak_timestamp": None, **extra}

    def add(name: str, make: Callable[[New], Scenario]):
        number = len(cases) + 1
        labels: dict[str, str] = {}

        def new(label: str, resident=False):
            if label not in labels:
                labels[label] = ids.make(number, len(labels) + 1, label)
                if resident:
                    members.append(member(labels[label]))
            return labels[label]

        cases.append(Case(name=name, **make(new)))

    def simple(name: str, kind: str, first: Callable[[New], Payload],
               second: Callable[[New], Payload] | None = None, **extra: Unpack[Options]):
        """`first`/`second` take `new` and return the payload; no `second` repeats the same payload."""
        def make(new: New) -> Scenario:
            again = [(kind, second(new))] if second else [(kind, first(new))]
            return {"event": (kind, first(new)), "again": again, **extra}
        add(name, make)

    def changed_back(name: str, kind: str, value: Callable[[New, str], Payload],
                     before: Callable[[New], list[Event]] | None = None, **extra: Unpack[Options]):
        """A changes to B and back to A: the first and third payloads are identical and both are real."""
        def make(new: New) -> Scenario:
            return {"before": before(new) if before else [], "event": (kind, value(new, "A")),
                    "again": [(kind, value(new, "B")), (kind, value(new, "A"))], **extra}
        add(name, make)

    # Members
    def joined(new: New) -> Scenario:
        m = new("member")
        first: Payload = {"guild_id": GUILD, **member(m, iso(now - 4000))}
        second: Payload = {"guild_id": GUILD, **member(m, iso(now - 1000))}
        return {"event": ("GUILD_MEMBER_ADD", first),
                "again": [("GUILD_MEMBER_REMOVE", {"guild_id": GUILD, "user": user(m)}), ("GUILD_MEMBER_ADD", second)]}
    add("member joins", joined)

    def left(new: New) -> Scenario:  # the bot says goodbye only to members whose join it saw
        m = new("member")
        def came(at: int) -> Event:
            return ("GUILD_MEMBER_ADD", {"guild_id": GUILD, **member(m, iso(at))})
        gone: Event = ("GUILD_MEMBER_REMOVE", {"guild_id": GUILD, "user": user(m)})
        return {"before": [came(now - 4000)], "event": gone, "again": [came(now - 1000), gone]}
    add("member leaves", left)

    changed_back("member updated", "GUILD_MEMBER_UPDATE", lambda new, v: {
        "guild_id": GUILD, **member(new("member", True)), "nick": f"nick{v}",
        "roles": [s["member_role"]] if v == "A" else []})

    # Messages
    def plain(new: New, which=1, at=0):
        return message(new(f"message{which}"), new("member", True), s["general"], f"made up sentence number {which}", now + at)
    simple("message sent", "MESSAGE_CREATE", plain, lambda new: plain(new, 2, 500),
           note="XP has a 60 second cooldown, so the second message earns none")
    simple("short message sent", "MESSAGE_CREATE",
           lambda new: message(new("message1"), new("member", True), s["general"], "hi", now),
           lambda new: message(new("message2"), new("member", True), s["general"], "hi", now + 500))
    simple("custom command", "MESSAGE_CREATE",
           lambda new: message(new("message1"), new("member", True), s["command"], "!hello", now),
           lambda new: message(new("message2"), new("member", True), s["command"], "!hello", now + 500))
    simple("message in a sticky channel", "MESSAGE_CREATE",
           lambda new: message(new("message1"), new("member", True), s["sticky"], "a made up sentence of words", now),
           lambda new: message(new("message2"), new("member", True), s["sticky"], "a made up sentence of words", now + 500),
           note="the sticky waits for quiet, so two messages close together repost it once")
    simple("message automod blocks", "MESSAGE_CREATE",
           lambda new: message(new("message1"), new("member", True), s["automod"], "free nitro https://discord-gifts.example @everyone", now),
           lambda new: message(new("message2"), new("member", True), s["automod"], "free nitro https://discord-gifts.example @everyone", now + 500))

    def edited(new: New, stamp: int) -> Payload:
        m = message(new("message1"), new("member", True), s["general"], f"edited {stamp}", now)
        return {**m, "edited_timestamp": iso(now + stamp)}
    add("message edited", lambda new: {
        "before": [("MESSAGE_CREATE", plain(new))], "event": ("MESSAGE_UPDATE", edited(new, 100)),
        "again": [("MESSAGE_UPDATE", edited(new, 900))]})
    add("message edited without a time", lambda new: {
        "before": [("MESSAGE_CREATE", plain(new))],
        "event": ("MESSAGE_UPDATE", {**plain(new), "pinned": True}),
        "again": [("MESSAGE_UPDATE", {**plain(new), "pinned": False}), ("MESSAGE_UPDATE", {**plain(new), "pinned": True})]})
    def deleted(new: New, n: int) -> Event:
        return ("MESSAGE_DELETE", {"id": new(f"message{n}"), "channel_id": s["general"], "guild_id": GUILD})
    add("message deleted", lambda new: {
        "before": [("MESSAGE_CREATE", plain(new, 1)), ("MESSAGE_CREATE", plain(new, 2, 5))],
        "event": deleted(new, 1), "again": [deleted(new, 2)]})
    def bulk(new: New, n: int) -> Event:
        return ("MESSAGE_DELETE_BULK", {
        "ids": [new(f"message{n}"), new(f"message{n + 1}")], "channel_id": s["general"], "guild_id": GUILD})
    add("messages bulk deleted", lambda new: {
        "before": [("MESSAGE_CREATE", plain(new, n, n)) for n in (1, 2, 3, 4)], "event": bulk(new, 1), "again": [bulk(new, 3)]})

    # Reactions and polls: on, off, on
    def reaction(kind: str, new: New, where: str, target: str, emoji: str, **extra: object) -> Event:
        return (kind, {"user_id": new("member", True), "channel_id": where, "message_id": target, "guild_id": GUILD,
                       "emoji": {"id": None, "name": emoji}, "type": 0, "burst": False, **extra})
    for name, where, target, emoji in (("reaction", s["general"], None, "👍"),
                                       ("role menu reaction", s["panel"], s["panel_message"], "✅")):
        def on(new: New, where=where, target: str | None = target, emoji=emoji):
            return reaction("MESSAGE_REACTION_ADD", new, where, target or new("message1"), emoji,
                            member=member(new("member", True)))

        def off(new: New, where=where, target: str | None = target, emoji=emoji):
            return reaction("MESSAGE_REACTION_REMOVE", new, where, target or new("message1"), emoji)
        add(f"{name} added", lambda new, on=on, off=off: {"event": on(new), "again": [off(new), on(new)]})
        add(f"{name} removed", lambda new, on=on, off=off: {"before": [on(new)], "event": off(new), "again": [on(new), off(new)]})
    add("reaction added again after a clear", lambda new: {"event": on(new, s["general"], None, "👍"), "again": [
        ("MESSAGE_REACTION_REMOVE_ALL", {"channel_id": s["general"], "message_id": new("message1"), "guild_id": GUILD}),
        on(new, s["general"], None, "👍")]})
    simple("all reactions cleared", "MESSAGE_REACTION_REMOVE_ALL", lambda new: {
        "channel_id": s["general"], "message_id": new("message1"), "guild_id": GUILD})
    simple("one emoji cleared", "MESSAGE_REACTION_REMOVE_EMOJI", lambda new: {
        "channel_id": s["general"], "message_id": new("message1"), "guild_id": GUILD, "emoji": {"id": None, "name": "👍"}})
    def vote(new: New) -> Payload:
        return {"user_id": new("member", True), "channel_id": s["general"], "message_id": new("message1"),
                        "guild_id": GUILD, "answer_id": 1}
    add("poll vote added", lambda new: {"event": ("MESSAGE_POLL_VOTE_ADD", vote(new)),
        "again": [("MESSAGE_POLL_VOTE_REMOVE", vote(new)), ("MESSAGE_POLL_VOTE_ADD", vote(new))]})
    add("poll vote removed", lambda new: {"before": [("MESSAGE_POLL_VOTE_ADD", vote(new))],
        "event": ("MESSAGE_POLL_VOTE_REMOVE", vote(new)),
        "again": [("MESSAGE_POLL_VOTE_ADD", vote(new)), ("MESSAGE_POLL_VOTE_REMOVE", vote(new))]})

    # Channels and threads
    simple("channel created", "CHANNEL_CREATE", lambda new: channel(new("channel1")), lambda new: channel(new("channel2")))
    changed_back("channel updated", "CHANNEL_UPDATE", lambda new, v: channel(new("channel1"), name=f"name-{v}".lower()),
                 before=lambda new: [("CHANNEL_CREATE", channel(new("channel1")))])
    simple("channel deleted", "CHANNEL_DELETE", lambda new: channel(new("channel1")), lambda new: channel(new("channel2")))
    simple("pins changed", "CHANNEL_PINS_UPDATE",
           lambda new: {"guild_id": GUILD, "channel_id": new("channel1"), "last_pin_timestamp": iso(now)},
           lambda new: {"guild_id": GUILD, "channel_id": new("channel1"), "last_pin_timestamp": iso(now + 1000)})
    simple("last pin removed", "CHANNEL_PINS_UPDATE",
           lambda new: {"guild_id": GUILD, "channel_id": new("channel1"), "last_pin_timestamp": None},
           note="two real ones look the same as a duplicate")

    def thread(new: New, n=1, archived=False):
        return channel(new(f"thread{n}"), 11, "thread", parent_id=s["general"], owner_id=new("member", True),
                       last_message_id=None, message_count=0, member_count=1, rate_limit_per_user=0, total_message_sent=0,
                       thread_metadata={"archived": archived, "auto_archive_duration": 1440, "locked": False,
                                        "archive_timestamp": iso(now), "create_timestamp": iso(now)})
    simple("thread created", "THREAD_CREATE", lambda new: {**thread(new), "newly_created": True},
           lambda new: {**thread(new, 2), "newly_created": True})
    changed_back("thread updated", "THREAD_UPDATE", lambda new, v: thread(new, archived=v == "A"),
                 before=lambda new: [("THREAD_CREATE", thread(new))])
    def gone(new: New, n: int) -> Payload:
        return {"id": new(f"thread{n}"), "guild_id": GUILD, "parent_id": s["general"], "type": 11}
    add("thread deleted", lambda new: {
        "before": [("THREAD_CREATE", thread(new, 1)), ("THREAD_CREATE", thread(new, 2))],
        "event": ("THREAD_DELETE", gone(new, 1)), "again": [("THREAD_DELETE", gone(new, 2))]})
    simple("thread list synced", "THREAD_LIST_SYNC", lambda new: {
        "guild_id": GUILD, "channel_ids": [s["general"]], "threads": [thread(new)], "members": []},
        note="two real ones look the same as a duplicate")
    simple("own thread membership", "THREAD_MEMBER_UPDATE", lambda new: {
        "id": new("thread1"), "guild_id": GUILD, "user_id": new("member", True), "join_timestamp": iso(now), "flags": 1},
        lambda new: {"id": new("thread1"), "guild_id": GUILD, "user_id": new("member", True),
                     "join_timestamp": iso(now + 1000), "flags": 1})
    def enters(new: New, at: int) -> Event:
        return ("THREAD_MEMBERS_UPDATE", {
        "id": new("thread1"), "guild_id": GUILD, "member_count": 2, "added_members": [
            {"id": new("thread1"), "user_id": new("member", True), "join_timestamp": iso(now + at), "flags": 1}]})
    def exits(new: New) -> Event:
        return ("THREAD_MEMBERS_UPDATE", {
        "id": new("thread1"), "guild_id": GUILD, "member_count": 1, "removed_member_ids": [new("member", True)]})
    add("member enters thread", lambda new: {"event": enters(new, 0), "again": [exits(new), enters(new, 1000)]})
    add("member exits thread", lambda new: {"before": [enters(new, 0)], "event": exits(new), "again": [enters(new, 1000), exits(new)]})

    # Server structure
    def in_guild(key: str, value: object) -> Payload:
        return {"guild_id": GUILD, key: value}
    simple("role created", "GUILD_ROLE_CREATE", lambda new: in_guild("role", role(new("role1"))),
           lambda new: in_guild("role", role(new("role2"))))
    changed_back("role updated", "GUILD_ROLE_UPDATE", lambda new, v: in_guild("role", role(new("role1"), f"name{v}")),
                 before=lambda new: [("GUILD_ROLE_CREATE", in_guild("role", role(new("role1"))))])
    simple("role deleted", "GUILD_ROLE_DELETE", lambda new: in_guild("role_id", new("role1")),
           lambda new: in_guild("role_id", new("role2")))
    guild = guild_payload(members, s)
    add("server updated", lambda new: {
        "event": ("GUILD_UPDATE", update_payload(guild, new("icon1"))),
        # Guild rows have no case ID. Keep the original A/B/A and the three
        # safety-channel changes together so a missing row is attributed correctly.
        "again": [("GUILD_UPDATE", update_payload(guild, new("icon2"))), ("GUILD_UPDATE", update_payload(guild, new("icon1"))),
                  *(("GUILD_UPDATE", {**update_payload(guild, new("icon1")), "safety_alerts_channel_id": s[key]})
                    for key in ("audit", "general", "command"))]})
    def emojis(new: New, n: int) -> list[Payload]:
        return [{"id": new(f"emoji{i}"), "name": f"e{i}", "roles": [], "require_colons": True,
                             "managed": False, "animated": False, "available": True} for i in range(1, n + 1)]
    changed_back("emoji list changed", "GUILD_EMOJIS_UPDATE", lambda new, v: in_guild("emojis", emojis(new, 1 if v == "A" else 2)))
    def sticker(new: New, n: int) -> list[Payload]:
        return [{"id": new(f"sticker{i}"), "name": f"s{i}", "description": None, "tags": "x", "type": 2,
                               "format_type": 1, "available": True, "guild_id": GUILD} for i in range(1, n + 1)]
    changed_back("sticker list changed", "GUILD_STICKERS_UPDATE", lambda new, v: in_guild("stickers", sticker(new, 1 if v == "A" else 2)))
    def sound(new: New, name: str = "s", n: int = 1) -> Payload:
        return {"guild_id": GUILD, "sound_id": new(f"sound{n}"), "name": name, "volume": 1.0,
                                        "emoji_id": None, "emoji_name": None, "available": True, "user": user(new("member", True))}
    simple("sound created", "GUILD_SOUNDBOARD_SOUND_CREATE", sound, lambda new: sound(new, n=2))
    changed_back("sound updated", "GUILD_SOUNDBOARD_SOUND_UPDATE", lambda new, v: sound(new, v))
    simple("sound deleted", "GUILD_SOUNDBOARD_SOUND_DELETE", lambda new: {"guild_id": GUILD, "sound_id": new("sound1")},
           lambda new: {"guild_id": GUILD, "sound_id": new("sound2")})
    changed_back("sound list changed", "GUILD_SOUNDBOARD_SOUNDS_UPDATE", lambda new, v: {
        "guild_id": GUILD, "soundboard_sounds": [sound(new, n=n) for n in ((1,) if v == "A" else (1, 2))]})
    def integration(new: New, name: str = "i", n: int = 1) -> Payload:
        return {
        "guild_id": GUILD, "id": new(f"integration{n}"), "name": name, "type": "discord", "enabled": True,
        "account": {"id": "1", "name": "a"}, "user": user(new("member", True))}
    simple("integration added", "INTEGRATION_CREATE", integration, lambda new: integration(new, n=2))
    changed_back("integration updated", "INTEGRATION_UPDATE", integration)
    simple("integration removed", "INTEGRATION_DELETE", lambda new: {"guild_id": GUILD, "id": new("integration1")},
           lambda new: {"guild_id": GUILD, "id": new("integration2")})
    simple("integrations changed", "GUILD_INTEGRATIONS_UPDATE", lambda new: {"guild_id": GUILD},
           note="two real ones look the same as a duplicate")
    simple("webhooks changed", "WEBHOOKS_UPDATE", lambda new: {"guild_id": GUILD, "channel_id": new("channel1")},
           note="two real ones look the same as a duplicate")

    # Moderation
    def ban(new: New) -> Payload:
        return {"guild_id": GUILD, "user": user(new("member"))}
    add("member banned", lambda new: {"event": ("GUILD_BAN_ADD", ban(new)),
        "again": [("GUILD_BAN_REMOVE", ban(new)), ("GUILD_BAN_ADD", ban(new))]})
    add("member unbanned", lambda new: {"before": [("GUILD_BAN_ADD", ban(new))], "event": ("GUILD_BAN_REMOVE", ban(new)),
        "again": [("GUILD_BAN_ADD", ban(new)), ("GUILD_BAN_REMOVE", ban(new))]})
    def entry(new: New, n: int) -> Payload:
        return {"guild_id": GUILD, "id": new(f"entry{n}"), "user_id": s["owner"], "target_id": new("member", True),
                            "action_type": 24, "changes": [{"key": "nick", "old_value": "a", "new_value": f"b{n}"}]}
    simple("audit log entry", "GUILD_AUDIT_LOG_ENTRY_CREATE", lambda new: entry(new, 1), lambda new: entry(new, 2))
    def rule(new: New, name: str = "r", n: int = 1) -> Payload:
        return {
        "guild_id": GUILD, "id": new(f"rule{n}"), "name": name, "creator_id": new("member", True), "event_type": 1,
        "trigger_type": 1, "trigger_metadata": {"keyword_filter": ["x"], "regex_patterns": [], "allow_list": []},
        "actions": [{"type": 1, "metadata": {}}], "enabled": True, "exempt_roles": [], "exempt_channels": []}
    simple("filter rule created", "AUTO_MODERATION_RULE_CREATE", rule, lambda new: rule(new, n=2))
    changed_back("filter rule updated", "AUTO_MODERATION_RULE_UPDATE", rule)
    simple("filter rule deleted", "AUTO_MODERATION_RULE_DELETE", rule, lambda new: rule(new, n=2))
    def action(new: New, n: int = 1) -> Payload:
        return {
        "guild_id": GUILD, "action": {"type": 1, "metadata": {}}, "rule_id": new("rule1"), "rule_trigger_type": 1,
        "user_id": new("member", True), "channel_id": s["general"], "content": "x", "matched_keyword": "x",
        "matched_content": "x", **({"message_id": new(f"message{n}")} if n else {})}
    simple("filter rule fired", "AUTO_MODERATION_ACTION_EXECUTION", action, lambda new: action(new, 2))
    simple("filter rule blocked a message", "AUTO_MODERATION_ACTION_EXECUTION", lambda new: action(new, 0),
           note="a blocked message has no id, so two real ones look the same as a duplicate")

    # Invites, scheduled events, stages
    def invite(new: New, n: int) -> Payload:
        return {
        "guild_id": GUILD, "channel_id": s["general"], "code": f"code{new(f'invite{n}')}", "created_at": iso(now + n),
        "inviter": user(new("member", True)), "max_age": 0, "max_uses": 0, "temporary": False, "uses": 0}
    simple("invite created", "INVITE_CREATE", lambda new: invite(new, 1), lambda new: invite(new, 2))
    def unvite(new: New, n: int) -> Event:
        return ("INVITE_DELETE", {"guild_id": GUILD, "channel_id": s["general"], "code": f"code{new(f'invite{n}')}"})
    add("invite deleted", lambda new: {
        "before": [("INVITE_CREATE", invite(new, 1)), ("INVITE_CREATE", invite(new, 2))],
        "event": unvite(new, 1), "again": [unvite(new, 2)]})

    def scheduled(new: New, name="e", n=1, status=1) -> Payload:
        return {"id": new(f"event{n}"), "guild_id": GUILD, "channel_id": s["voice"], "creator_id": new("member", True),
                "name": name, "description": None, "scheduled_start_time": iso(now + 86_400_000), "scheduled_end_time": None,
                "privacy_level": 2, "status": status, "entity_type": 2, "entity_id": None, "entity_metadata": None,
                "user_count": 0, "image": None, "recurrence_rule": None}
    simple("event scheduled", "GUILD_SCHEDULED_EVENT_CREATE", scheduled, lambda new: scheduled(new, n=2))
    changed_back("event updated", "GUILD_SCHEDULED_EVENT_UPDATE", lambda new, v: scheduled(new, f"name{v}"),
                 before=lambda new: [("GUILD_SCHEDULED_EVENT_CREATE", scheduled(new))])
    add("event cancelled", lambda new: {
        "before": [("GUILD_SCHEDULED_EVENT_CREATE", scheduled(new, n=n)) for n in (1, 2)],
        "event": ("GUILD_SCHEDULED_EVENT_DELETE", scheduled(new, status=4)),
        "again": [("GUILD_SCHEDULED_EVENT_DELETE", scheduled(new, n=2, status=4))]})
    def rsvp(new: New) -> Payload:
        return {"guild_id": GUILD, "guild_scheduled_event_id": new("event1"), "user_id": new("member", True)}
    def made(new: New) -> Event:
        return ("GUILD_SCHEDULED_EVENT_CREATE", scheduled(new))
    add("event RSVP added", lambda new: {"before": [made(new)], "event": ("GUILD_SCHEDULED_EVENT_USER_ADD", rsvp(new)),
        "again": [("GUILD_SCHEDULED_EVENT_USER_REMOVE", rsvp(new)), ("GUILD_SCHEDULED_EVENT_USER_ADD", rsvp(new))]})
    add("event RSVP removed", lambda new: {
        "before": [made(new), ("GUILD_SCHEDULED_EVENT_USER_ADD", rsvp(new))],
        "event": ("GUILD_SCHEDULED_EVENT_USER_REMOVE", rsvp(new)),
        "again": [("GUILD_SCHEDULED_EVENT_USER_ADD", rsvp(new)), ("GUILD_SCHEDULED_EVENT_USER_REMOVE", rsvp(new))]})
    def stage(new: New, topic: str = "t", n: int = 1) -> Payload:
        return {"id": new(f"stage{n}"), "guild_id": GUILD, "channel_id": s["stage"], "topic": topic,
                                         "privacy_level": 2, "guild_scheduled_event_id": None}
    simple("stage opened", "STAGE_INSTANCE_CREATE", stage, lambda new: stage(new, n=2))
    changed_back("stage updated", "STAGE_INSTANCE_UPDATE", lambda new, v: stage(new, v),
                 before=lambda new: [("STAGE_INSTANCE_CREATE", stage(new))])
    simple("stage closed", "STAGE_INSTANCE_DELETE", stage, lambda new: stage(new, n=2))

    # Voice
    def v_in(new: New, where: str = s["voice"]) -> Event:
        return ("VOICE_STATE_UPDATE", voice(new("member", True), where, f"v{new('session')}"))
    def v_out(new: New) -> Event:
        return ("VOICE_STATE_UPDATE", voice(new("member", True), None, f"v{new('session')}"))
    add("voice joined", lambda new: {"event": v_in(new), "again": [v_out(new), v_in(new)]})
    add("voice left", lambda new: {"before": [v_in(new)], "event": v_out(new), "again": [v_in(new), v_out(new)]})
    add("voice left after a minute", lambda new: {"before": [v_in(new)], "event": v_out(new), "hold": True,
        "note": "voice XP has a 60 second cooldown; the short voice cases cover a real second visit"})
    add("voice moved", lambda new: {"before": [v_in(new)], "event": v_in(new, s["voice_two"]),
                                    "again": [v_in(new), v_in(new, s["voice_two"])]})
    add("own room requested", lambda new: {"event": v_in(new, s["generator"]), "again": [v_out(new), v_in(new, s["generator"])],
        "note": "one room for each owner, so the second visit reuses or replaces the room"})
    changed_back("voice status set", "VOICE_CHANNEL_STATUS_UPDATE", lambda new, v: {
        "guild_id": GUILD, "id": new("channel1"), "status": f"status{v}"})
    simple("voice effect sent", "VOICE_CHANNEL_EFFECT_SEND", lambda new: {
        "guild_id": GUILD, "channel_id": s["voice"], "user_id": new("member", True), "emoji": {"id": None, "name": "👍"},
        "animation_type": 0, "animation_id": 1}, note="two real ones look the same as a duplicate")

    # Presence, interactions, everything else
    def presence(new: New, v: str) -> Payload:
        activity: list[Payload] = [] if v == "B" else [{"name": "Fixture Game", "type": 0, "id": "a", "created_at": now,
                                         "application_id": new("game"), "timestamps": {"start": now - 1000}}]
        return {"guild_id": GUILD, "user": {"id": new("member", True)}, "status": "online" if v == "A" else "idle",
                "activities": activity, "client_status": {"desktop": "online"}}
    changed_back("presence changed", "PRESENCE_UPDATE", presence, before=lambda new: [v_in(new)])

    def interaction(new: New, n: int, kind: int, data: Payload, **extra: object) -> Payload:
        return {"id": new(f"interaction{n}"), "application_id": APP, "type": kind, "data": data, "guild_id": GUILD,
                "guild": {"id": GUILD, "locale": "en-US", "features": []}, "channel_id": s["general"],
                "channel": {"id": s["general"], "type": 0, "name": "general", "guild_id": GUILD, "permissions": "0"},
                "member": {**member(new("member", True)), "permissions": "104324673"}, "token": f"token{new(f'interaction{n}')}",
                "version": 1, "app_permissions": "8", "locale": "en-US", "guild_locale": "en-US", "entitlements": [],
                "authorizing_integration_owners": {"0": GUILD}, "context": 0, "attachment_size_limit": 10485760, **extra}
    def slash(new: New, n: int) -> Payload:
        return interaction(new, n, 2, {"id": command_id("rank"), "name": "rank", "type": 1, "guild_id": GUILD})
    simple("slash command", "INTERACTION_CREATE", lambda new: slash(new, 1), lambda new: slash(new, 2))
    def button(new: New, n: int) -> Payload:
        return interaction(
        new, n, 3, {"custom_id": "two:self-role:buttons:one", "component_type": 2},
        message=message(s["button_message"], APP, s["general"], "", now))
    simple("role button pressed", "INTERACTION_CREATE", lambda new: button(new, 1), lambda new: button(new, 2))
    def ticket(new: New, n: int):
        return interaction(
        new, n, 3, {"custom_id": "two:tickets:open", "component_type": 2},
        message=message(s["ticket_message"], APP, s["ticket_panel"], "", now))
    simple("ticket opened", "INTERACTION_CREATE", lambda new: ticket(new, 1), lambda new: ticket(new, 2), last=True,
           note="one open ticket for each member, so the second request is refused")
    simple("command permissions changed", "APPLICATION_COMMAND_PERMISSIONS_UPDATE", lambda new: {
        "id": new("command1"), "application_id": APP, "guild_id": GUILD, "permissions": []})
    simple("bot user updated", "USER_UPDATE", lambda new: BOT_USER)
    add("server unavailable and back", lambda new: {
        "event": ("GUILD_CREATE", guild), "note": "sent again after an outage; the roster is merged, not added"})

    # Unarchiving sends another membership update without changing the original join time.
    def own_membership(new: New, flags: int) -> Payload:
        return {"id": new("thread1"), "guild_id": GUILD, "user_id": APP,
                "join_timestamp": iso(now), "flags": flags}

    def reopen(new: New) -> Scenario:
        cycle: list[Event] = [("THREAD_UPDATE", thread(new, archived=True)), ("THREAD_UPDATE", thread(new))]
        update: Event = ("THREAD_MEMBER_UPDATE", own_membership(new, 1))
        return {"before": cycle, "event": update, "again": [*cycle, update]}

    add("thread reopened with unchanged membership", reopen)
    changed_back("thread membership flags", "THREAD_MEMBER_UPDATE",
                 lambda new, v: own_membership(new, 1 if v == "A" else 2))

    # An unban while neither moderation permission is present leaves no sequence gap.
    def bot_role(permissions: str) -> Event:
        return ("GUILD_ROLE_UPDATE", in_guild("role", role("1600000000000000999", "bot", permissions, 50)))

    add("ban after losing visibility", lambda new: {"event": ("GUILD_BAN_ADD", ban(new)),
        "again": [bot_role("0"), bot_role("8"), ("GUILD_BAN_ADD", ban(new)),
                  ("GUILD_BAN_REMOVE", ban(new)), ("GUILD_BAN_ADD", ban(new))]})

    def appearance(new: New, field: str, values: list[object]) -> Scenario:
        def update(value: object) -> Event:
            return ("GUILD_MEMBER_UPDATE", {"guild_id": GUILD, **member(new("member", True)), field: value})
        return {"event": update(values[0]), "again": [update(v) for v in values[1:]]}

    add("member banner", lambda new: appearance(new, "banner", [v * 32 for v in "abc"]))
    add("member decoration", lambda new: appearance(new, "avatar_decoration_data",
        [{"asset": v * 32, "sku_id": new("sku")} for v in "ab"]))
    add("member collectibles", lambda new: appearance(new, "collectibles",
        [{"nameplate": {"asset": v, "sku_id": new("sku"), "label": "fixture", "palette": "blue"}} for v in "ab"]))

    usernames = {str(user(i)["username"]): f"@{name}" for i, name in ids.names.items()}
    names = {GUILD: "guild", **usernames, APP: "bot", **{v: k for k, v in s.items()}, **ids.names}
    guild["members"] = members
    guild["member_count"] = len(members)
    world: World = {"guild": guild, "members": members, "bot_user": BOT_USER, "now": now, "fresh_id": 1_610_000_000_000_000_000,
             "messages": [(where, {"id": mid, "content": "menu", "components": [{"type": 1, "components": [
                 {"type": 2, "style": 1, "label": "One", "custom_id": custom}]}]}) for where, mid, custom in (
                 (s["ticket_panel"], s["ticket_message"], "two:tickets:open"),
                 (s["panel"], s["panel_message"], "none"), (s["general"], s["button_message"], "two:self-role:buttons:one"))],
             "application": {"id": APP, "name": "fixture", "description": "", "flags": 8953856, "icon": None,
                             "bot_public": False, "bot_require_code_grant": False, "summary": "", "verify_key": "0" * 64,
                             "owner": user(s["owner"]), "team": None}}
    return world, cases, names


def guild_payload(members: list[Payload], s: dict[str, str]) -> Payload:
    voice_like: Payload = {"bitrate": 64000, "user_limit": 0, "rtc_region": None}
    channels = [channel(s["general"], name="general"), channel(s["voice"], 2, "voice", **voice_like),
                channel(s["voice_two"], 2, "voice-two", **voice_like), channel(s["lobby"], 2, "lobby", **voice_like),
                channel(s["generator"], 2, "generator", parent_id=s["category"], **voice_like),
                channel(s["category"], 4, "rooms"), channel(s["stage"], 13, "stage", **voice_like),
                channel(s["ticket_category"], 4, "tickets")]
    channels += [channel(s[name], name=name) for name in
                 ("goodbye", "landing", "sticky", "command", "panel", "looking", "ticket_panel", "automod", "audit")]
    roles = [role(GUILD, "@everyone", "104324673", 0), role(s["staff_role"], "staff", "8192", 5)]
    roles += [role(s[name], name, "0", index) for index, name in enumerate(("member_role", "reaction_role", "button_role", "level_role"), 1)]
    roles += [role("1600000000000000999", "bot", "8", 50)]
    members.append({"user": user(APP, True), "nick": None, "avatar": None, "roles": ["1600000000000000999"],
                    "joined_at": "2026-01-01T00:00:00.000000+00:00", "premium_since": None, "deaf": False, "mute": False,
                    "flags": 0, "pending": False, "communication_disabled_until": None})
    return {"id": GUILD, "name": "Fixture", "owner_id": s["owner"], "afk_channel_id": None, "afk_timeout": 300,
            "application_id": None, "banner": None, "default_message_notifications": 1, "description": None,
            "discovery_splash": None, "emojis": [], "explicit_content_filter": 0, "features": [], "icon": None,
            "joined_at": "2026-01-01T00:00:00.000000+00:00", "large": False, "max_members": 1000, "max_presences": None,
            "mfa_level": 0, "nsfw_level": 0, "preferred_locale": "en-US", "premium_progress_bar_enabled": False,
            "premium_subscription_count": 0, "premium_tier": 0, "public_updates_channel_id": None, "roles": roles,
            "rules_channel_id": None, "safety_alerts_channel_id": None, "splash": None, "stickers": [],
            "system_channel_flags": 0, "system_channel_id": None, "vanity_url_code": None, "verification_level": 0,
            "widget_channel_id": None, "widget_enabled": False, "channels": channels, "threads": [], "voice_states": [],
            "presences": [], "stage_instances": [], "guild_scheduled_events": [], "unavailable": False}


def update_payload(guild: Payload, marker: str) -> Payload:
    skip = ("channels", "threads", "voice_states", "presences", "stage_instances", "guild_scheduled_events", "members",
            "member_count", "joined_at", "large", "unavailable")
    return {**{k: v for k, v in guild.items() if k not in skip}, "description": marker}


if __name__ == "__main__":
    built = build(int(time.time() * 1000))
    print(json.dumps({"cases": len(built[1]), "types": len({c.event[0] for c in built[1]})}))
