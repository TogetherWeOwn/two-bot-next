#!/usr/bin/env python3
"""Read-only count of staging voice rooms where an ordinary member cannot start music.

An ordinary member holds only @everyone. Music needs View Channel, Connect and Use Application
Commands in the room. The output holds counts only: no room, role or member identifier, and
member overwrites are never read.

For each bit an ordinary member lacks, the count says whether the room's @everyone overwrite
denies it (explicit) or the server's @everyone role never grants it (base). Every role a member
can hold is then applied alone on top of @everyone, the way Discord combines them, to count rooms
that role opens or closes (effective access). Only bot roles (tags.bot_id) are left out: managed
integration, subscriber and booster roles belong to members. Raw role overwrite denies are counted
separately, whether or not they change anyone's access.

Missing @everyone, an empty or malformed role or channel list, role tags that are not Discord's
shape (an ID, or a flag present as null), no voice rooms or an overwrite for an unknown role fails
the audit instead of reporting a clean server.

With AUDIT_MAPPING_KEY (64 hex) and AUDIT_MAPPING_PATH set, the audit also writes one row per
exception room, keyed by HMAC-SHA256(key, room ID) instead of the ID. Only a holder of the key
can match rows to rooms: `music_room_audit.py reconcile <mapping> <summary>` with the key in
AUDIT_MAPPING_KEY, the room IDs they can see on stdin, and <summary> the JSON line the same run
printed. Two checks, both required:

- Complete: the summary's mapping_seal, HMAC-SHA256(key, the summary's counts and the mapping rows),
  matches. Two runs can share a key and every total yet still differ in which room or how many roles,
  so only the seal shows the two files come from the same run. Every count must be one audit could
  print (a non-negative int, at least one voice room, no room count above it, role evidence only
  with member roles), the rows must add up to the counts, and no row can count more roles than the
  server has member roles. The two files can still be an older run's: nothing in them shows freshness.
- Matched: every row shows a cause one role on top of @everyone can produce (an opening only where
  an ordinary member is blocked, a closure only where they are not and a role overwrite denies) and
  matches exactly one of the supplied room IDs. Input that leaves a row unmatched fails.

Room IDs follow audit's rule on both sides. Errors are fixed sentences: no ID, digest, count or other
input value. The audit applies one role at a time and leaves out
member overwrites: a member holding several roles, or with their own overwrite, is not modelled.
"""
import hashlib
import hmac
import json
import os
import re
import sys
import urllib.request
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json, no_redirect_opener, read_with_overflow

ADMINISTRATOR = 1 << 3
BITS = {"view_channel": 1 << 10, "connect": 1 << 20, "use_application_commands": 1 << 31}
MUSIC = sum(BITS.values())
VOICE_TYPES = (2, 13)
READ_LIMIT = 4 * 1024 * 1024
KEY = re.compile(r"[0-9a-f]{64}")
# A Discord bot token: three base64url parts. Rejects a "Bot " prefix, stray whitespace and the "disarmed" placeholder.
TOKEN = re.compile(r"[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+")
ID = re.compile(r"[1-9][0-9]{0,19}")
PERMISSIONS = re.compile(r"[0-9]+")
# Discord's limits for one server: 500 channels and 250 roles, @everyone included. Audit refuses an answer beyond them, so
# reconcile can refuse a summary that counts more.
MAX_CHANNELS = 500
MAX_ROLES = 250


def effective(guild_id, base, held, overwrites):
    """Discord's permissions for a member holding @everyone plus `held` roles, member overwrites left out."""
    if base & ADMINISTRATOR:
        return MUSIC
    allowed = base
    for overwrite in overwrites:
        if overwrite["id"] == guild_id:
            allowed = (allowed & ~int(overwrite["deny"])) | int(overwrite["allow"])
    deny = allow = 0
    for overwrite in overwrites:
        if overwrite["id"] in held:
            deny |= int(overwrite["deny"])
            allow |= int(overwrite["allow"])
    return (allowed & ~deny) | allow


def missing(permissions):
    return [name for name, bit in BITS.items() if not permissions & bit]


class Incomplete(ValueError):
    """Data the audit cannot trust. The message names no room, role or member."""


def need(condition, message):
    if not condition:
        raise Incomplete(message)


def is_id(value):
    """A Discord ID: a nonzero unsigned 64-bit integer written without leading zeros."""
    return isinstance(value, str) and ID.fullmatch(value) is not None and int(value) < 2 ** 64


def bits(value, what):
    need(isinstance(value, str) and PERMISSIONS.fullmatch(value), f"{what} has no permission string")
    return int(value)


# Discord's role tags: IDs, or flags that are present with a null value. Any other shape fails the audit.
ID_TAGS = {"bot_id", "integration_id", "subscription_listing_id"}
FLAG_TAGS = {"premium_subscriber", "available_for_purchase", "guild_connections"}


def role_tags(role):
    tags = role.get("tags", {})
    need(isinstance(tags, dict) and set(tags) <= ID_TAGS | FLAG_TAGS, "a role has unknown tags")
    for name, value in tags.items():
        need(value is None if name in FLAG_TAGS else is_id(value), "a role has malformed tags")
    need(isinstance(role.get("managed", False), bool) and ("bot_id" not in tags or role.get("managed") is True),
         "a role's managed flag disagrees with its tags")
    return tags


def parse_roles(guild_id, roles):
    """@everyone's permissions, {role ID: permissions} for roles a member can hold, and the bot role IDs."""
    need(isinstance(roles, list) and roles and len(roles) <= MAX_ROLES, "the role list is empty, malformed or beyond Discord's limit")
    everyone, member, bots, seen = None, {}, set(), set()
    for role in roles:
        need(isinstance(role, dict) and is_id(role.get("id")), "a role has no ID")
        need(role["id"] not in seen, "a role ID repeats")
        seen.add(role["id"])
        permissions = bits(role.get("permissions"), "a role")
        tags = role_tags(role)
        if role["id"] == guild_id:
            everyone = permissions
        elif "bot_id" in tags:
            bots.add(role["id"])
        else:
            member[role["id"]] = permissions
    need(everyone is not None, "the @everyone role is missing")
    return everyone, member, bots


def role_overwrites(room, known_roles):
    overwrites = room.get("permission_overwrites")
    need(isinstance(overwrites, list), "a voice room has no overwrite list")
    targets = set()
    for overwrite in overwrites:
        need(isinstance(overwrite, dict) and is_id(overwrite.get("id")) and type(overwrite.get("type")) is int
             and overwrite["type"] in (0, 1), "an overwrite is malformed")
        bits(overwrite.get("allow"), "an overwrite")
        bits(overwrite.get("deny"), "an overwrite")
        need((overwrite["type"], overwrite["id"]) not in targets, "an overwrite repeats")
        targets.add((overwrite["type"], overwrite["id"]))
        need(overwrite["type"] == 1 or overwrite["id"] in known_roles, "a role overwrite targets an unknown role")
    return [overwrite for overwrite in overwrites if overwrite["type"] == 0]


def classify(guild_id, everyone, member_roles, overwrites):
    everyone_overwrite = next((overwrite for overwrite in overwrites if overwrite["id"] == guild_id), None)
    lacks = missing(effective(guild_id, everyone, set(), overwrites))
    explicit = [name for name in lacks if everyone_overwrite and int(everyone_overwrite["deny"]) & BITS[name]]
    with_role = [missing(effective(guild_id, everyone | permissions, {role}, overwrites)) for role, permissions in member_roles.items()]
    return {
        "lacks": lacks,
        "explicit_deny": explicit,
        "base_missing": [name for name in lacks if name not in explicit],
        "raw_role_deny": [name for name, bit in BITS.items()
                          if any(overwrite["id"] in member_roles and int(overwrite["deny"]) & bit for overwrite in overwrites)],
        "roles_that_open": sum(1 for gaps in with_role if lacks and not gaps),
        "roles_that_close": sum(1 for gaps in with_role if not lacks and gaps),
    }


def audit(guild_id, roles, channels, key=None):
    need(is_id(guild_id), "the server ID is malformed")
    everyone, member_roles, bot_roles = parse_roles(guild_id, roles)
    need(isinstance(channels, list) and len(channels) <= MAX_CHANNELS, "the channel list is malformed or beyond Discord's limit")
    for channel in channels:
        need(isinstance(channel, dict) and is_id(channel.get("id")) and type(channel.get("type")) is int, "a channel is malformed")
    need(len({channel["id"] for channel in channels}) == len(channels), "a channel ID repeats")
    rooms = [channel for channel in channels if channel["type"] in VOICE_TYPES]
    need(rooms, "no voice rooms")
    known_roles = {guild_id, *member_roles, *bot_roles}
    found = [(room, classify(guild_id, everyone, member_roles, role_overwrites(room, known_roles))) for room in rooms]
    counts = {"voice_rooms": len(rooms), "member_roles": len(member_roles), "bot_roles_left_out": len(bot_roles),
              **tally(evidence for _, evidence in found)}
    if not key:
        return counts, []
    rows = sorted(({"room": digest(key, room["id"]), **evidence} for room, evidence in found
                   if evidence["lacks"] or evidence["raw_role_deny"] or evidence["roles_that_close"]), key=lambda row: row["room"])
    counts["mapping_rows"] = len(rows)
    return {**counts, "mapping_seal": seal(key, counts, rows)}, rows


def tally(found):
    """The summary's room counts. Every room they count has a mapping row, so a whole mapping gives the same totals."""
    per_bit = lambda: dict.fromkeys(BITS, 0)
    counts = {"ordinary_member_cannot_start_music": 0, "ordinary_member_lacks": per_bit(),
              "lacks_by_explicit_everyone_deny": per_bit(), "lacks_by_base_permission": per_bit(),
              "raw_role_overwrite_denies": per_bit(), "effective_rooms_a_role_opens": 0, "effective_rooms_closed_to_a_role": 0}
    for evidence in found:
        counts["ordinary_member_cannot_start_music"] += bool(evidence["lacks"])
        for field, total in (("lacks", "ordinary_member_lacks"), ("explicit_deny", "lacks_by_explicit_everyone_deny"),
                             ("base_missing", "lacks_by_base_permission"), ("raw_role_deny", "raw_role_overwrite_denies")):
            for name in evidence[field]:
                counts[total][name] += 1
        counts["effective_rooms_a_role_opens"] += bool(evidence["roles_that_open"])
        counts["effective_rooms_closed_to_a_role"] += bool(evidence["roles_that_close"])
    return counts


PER_BIT = {name for name, value in tally([]).items() if isinstance(value, dict)}
SUMMARY = {"voice_rooms", "member_roles", "bot_roles_left_out", "mapping_rows", *tally([])}


def digest(key, room_id):
    return hmac.new(bytes.fromhex(key), room_id.encode(), hashlib.sha256).hexdigest()


def seal(key, counts, rows):
    """Binds a summary to its exact mapping: any changed count or row, or another run's file, gives another seal."""
    canonical = json.dumps({"counts": counts, "rows": rows}, sort_keys=True, separators=(",", ":"))
    return hmac.new(bytes.fromhex(key), canonical.encode(), hashlib.sha256).hexdigest()


def is_evidence(row):
    """A mapping row exactly as audit writes it: its digest and why the room is an exception."""
    names = ("lacks", "explicit_deny", "base_missing", "raw_role_deny")
    counts = ("roles_that_open", "roles_that_close")
    if not (isinstance(row, dict) and set(row) == {"room", *names, *counts} and isinstance(row["room"], str)
            and KEY.fullmatch(row["room"])):
        return False
    if not all(isinstance(row[name], list) and all(isinstance(bit, str) for bit in row[name])
               and len(set(row[name])) == len(row[name]) and set(row[name]) <= set(BITS) for name in names):
        return False
    if not all(type(row[count]) is int and row[count] >= 0 for count in counts):
        return False
    lacks, explicit, base = (set(row[name]) for name in names[:3])
    # One role on top of @everyone opens only a room an ordinary member cannot use, and closes only one they can, through
    # a role overwrite deny.
    possible = (not row["roles_that_open"] or lacks) and (not row["roles_that_close"] or (not lacks and row["raw_role_deny"]))
    return (explicit | base == lacks and not explicit & base and bool(possible)
            and bool(lacks or row["raw_role_deny"] or row["roles_that_close"]))


def summary_counts(summary):
    """A keyed run's summary as counts audit could have printed, without its seal. Errors never repeat a value from it.

    Every count is a non-negative int (not a bool). Rooms and roles, @everyone included, fit Discord's server limits. There
    is at least one voice room, and no room count exceeds them.
    Raw role denies and role openings and closures need a member role, because audit counts only member roles' overwrites.
    """
    need(isinstance(summary, dict) and set(summary) == {"mapping_seal", *SUMMARY}, "the summary is not a keyed run's summary")
    count = lambda value: type(value) is int and value >= 0
    per_room = {name: value for name, value in summary.items() if name not in ("mapping_seal", "voice_rooms", "member_roles", "bot_roles_left_out")}
    need(all(count(summary[name]) for name in ("voice_rooms", "member_roles", "bot_roles_left_out"))
         and all(isinstance(value, dict) and set(value) == set(BITS) and all(count(n) for n in value.values())
                 if name in PER_BIT else count(value) for name, value in per_room.items()),
         "the summary holds a count that is not a non-negative whole number")
    rooms = summary["voice_rooms"]
    need(rooms <= MAX_CHANNELS and 1 + summary["member_roles"] + summary["bot_roles_left_out"] <= MAX_ROLES,
         "the summary counts more rooms or roles than a Discord server can hold")
    need(rooms >= 1 and all(max(value.values()) <= rooms if name in PER_BIT else value <= rooms for name, value in per_room.items()),
         "the summary counts no voice rooms, or more exception rooms than voice rooms")
    by_role = [summary["effective_rooms_a_role_opens"], summary["effective_rooms_closed_to_a_role"],
               *summary["raw_role_overwrite_denies"].values()]
    need(summary["member_roles"] or not any(by_role), "the summary credits roles to a server with no member roles")
    return {name: value for name, value in summary.items() if name != "mapping_seal"}


def complete(key, rows, summary):
    """Fails unless the mapping is the whole of the run that printed `summary`, and that run could have produced it.

    Matching (reconcile) proves only that each supplied row names exactly one supplied room. A truncated, empty or
    other run's mapping still matches; only the seal over this summary and these rows shows they belong together. Nothing
    here shows the pair is fresh: an older run's matching files pass, so take both from the run you mean to review.
    """
    need(isinstance(rows, list) and all(is_evidence(row) for row in rows), "the mapping is malformed")
    counts = summary_counts(summary)
    need(isinstance(summary["mapping_seal"], str)
         and hmac.compare_digest(summary["mapping_seal"], seal(key, counts, rows)), "the summary and mapping are not from the same run")
    need(counts["mapping_rows"] == len(rows), "the mapping's row count differs from the run's summary")
    differ = sum(1 for name, value in tally(rows).items() if counts[name] != value)
    need(not differ, "the mapping's rows disagree with the run's summary counts")
    roles = counts["member_roles"]
    beyond = sum(1 for row in rows if max(row["roles_that_open"], row["roles_that_close"]) > roles)
    need(not beyond, "a mapping row counts more roles than the server's member roles")


def reconcile(key, rows, lines):
    """Each mapping row with the one room ID it matches. Fails unless every row matches exactly one ID.

    This does not show the mapping is whole: check it against the same run's summary with `complete` first.
    """
    need(isinstance(key, str) and KEY.fullmatch(key), "the key is not 64 hex characters")
    need(isinstance(rows, list), "the mapping is malformed")
    missing = sum(1 for row in rows if not is_evidence(row))
    need(not missing, "a mapping row does not show why its room is listed")
    by_digest = {row["room"]: row for row in rows}
    need(len(by_digest) == len(rows), "a mapping row repeats")
    ids = [line.strip() for line in lines if line.strip()]
    malformed = sum(1 for room_id in ids if not is_id(room_id))
    need(not malformed, "an input line is not a room ID")
    need(len(set(ids)) == len(ids), "a room ID repeats in the input")
    named = [{**by_digest[found], "room": room_id} for room_id in ids if (found := digest(key, room_id)) in by_digest]
    need(len(named) == len(rows), "a mapping row matches no supplied room ID")
    return named


def read(opener, token, path):
    request = urllib.request.Request(f"https://discord.com/api/v10{path}",
                                     headers={"Authorization": f"Bot {token}", "User-Agent": "two-bot-next music room audit"})
    with opener.open(request, timeout=10) as response:
        body = read_with_overflow(response, READ_LIMIT)
    if len(body) > READ_LIMIT:
        raise ValueError("read too large")
    return decode_json(body.decode("utf-8"))


def preflight(environ):
    """Each run input as ok, missing or malformed, never its value. GitHub passes an unset secret or variable as ""."""
    checks = {"AUDIT_BOT_TOKEN": TOKEN.fullmatch, "AUDIT_GUILD_ID": is_id, "AUDIT_MAPPING_KEY": KEY.fullmatch}
    return {name: "missing" if not environ.get(name) else "ok" if check(environ[name]) else "malformed"
            for name, check in checks.items()}


def main():
    key = os.environ.get("AUDIT_MAPPING_KEY", "")
    if len(sys.argv) == 4 and sys.argv[1] == "reconcile":
        if not KEY.fullmatch(key):
            sys.exit("AUDIT_MAPPING_KEY must be 64 hex characters")
        try:
            rows = decode_json(Path(sys.argv[2]).read_text())
            complete(key, rows, decode_json(Path(sys.argv[3]).read_text()))
            named = reconcile(key, rows, sys.stdin)
        except Incomplete as error:
            sys.exit(f"reconcile failed: {error}")
        except Exception as error:
            sys.exit(f"reconcile failed: {type(error).__name__}")
        print(json.dumps(named, indent=2, sort_keys=True))
        return
    # The run log keeps this line; stdout stays the one JSON line the reviewer's reconcile reads.
    inputs = preflight(os.environ)
    print(json.dumps({"preflight": inputs}, sort_keys=True), file=sys.stderr)
    # The mapping key is optional: only a malformed one stops the audit.
    failed = [f"{name} {state}" for name, state in inputs.items()
              if state == "malformed" or state == "missing" and name != "AUDIT_MAPPING_KEY"]
    if failed:
        sys.exit(f"preflight failed: {', '.join(failed)}")
    token, guild_id = os.environ["AUDIT_BOT_TOKEN"], os.environ["AUDIT_GUILD_ID"]
    mapping = os.environ.get("AUDIT_MAPPING_PATH", "")
    if bool(key) != bool(mapping):
        sys.exit("AUDIT_MAPPING_KEY and AUDIT_MAPPING_PATH go together")
    opener = no_redirect_opener()
    try:
        counts, rows = audit(guild_id, read(opener, token, f"/guilds/{guild_id}/roles"),
                             read(opener, token, f"/guilds/{guild_id}/channels"), key or None)
    except Incomplete as error:
        sys.exit(f"audit failed: {error}")
    except Exception as error:
        sys.exit(f"audit failed: {type(error).__name__}")
    if mapping:
        Path(mapping).write_text(json.dumps(rows, indent=2, sort_keys=True))
    print(json.dumps(counts, sort_keys=True))


if __name__ == "__main__":
    main()
