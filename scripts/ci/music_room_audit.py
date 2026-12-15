#!/usr/bin/env python3
"""Read-only count of staging voice rooms where an ordinary member cannot start music.

An ordinary member holds only @everyone. Music needs View Channel, Connect and Use Application
Commands in the room. The output holds counts only: no room, role or member identifier, and
member overwrites are never read.

For each bit an ordinary member lacks, the count says whether the room's @everyone overwrite
denies it (explicit) or the server's @everyone role never grants it (base). Each role a member
can hold (bot roles excluded) is also applied on top of @everyone, the way Discord combines
them, to count rooms a role opens and rooms whose holders lose music.

With AUDIT_MAPPING_KEY (64 hex) and AUDIT_MAPPING_PATH set, the audit also writes one row per
exception room, keyed by HMAC-SHA256(key, room ID) instead of the ID. Only a holder of the key
can match rows to rooms: `music_room_audit.py reconcile <mapping>` with the key in
AUDIT_MAPPING_KEY and the room IDs they can see on stdin.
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
SNOWFLAKE = re.compile(r"[1-9][0-9]{16,19}")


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


def classify(guild_id, roles, room):
    everyone = int(next(role["permissions"] for role in roles if role["id"] == guild_id))
    overwrites = [overwrite for overwrite in room.get("permission_overwrites") or [] if int(overwrite["type"]) == 0]
    everyone_overwrite = next((overwrite for overwrite in overwrites if overwrite["id"] == guild_id), None)
    lacks = missing(effective(guild_id, everyone, set(), overwrites))
    explicit = [name for name in lacks if everyone_overwrite and int(everyone_overwrite["deny"]) & BITS[name]]
    member_roles = [role for role in roles if role["id"] != guild_id and not role.get("managed")]
    with_role = [missing(effective(guild_id, everyone | int(role["permissions"]), {role["id"]}, overwrites)) for role in member_roles]
    return {
        "lacks": lacks,
        "explicit_deny": explicit,
        "base_missing": [name for name in lacks if name not in explicit],
        "role_deny": [name for name, bit in BITS.items()
                      if any(overwrite["id"] != guild_id and int(overwrite["deny"]) & bit for overwrite in overwrites)],
        "opened_by_roles": sum(1 for gaps in with_role if lacks and not gaps),
        "closed_to_roles": sum(1 for gaps in with_role if not lacks and gaps),
    }


def audit(guild_id, roles, channels, key=None):
    rooms = [channel for channel in channels if channel.get("type") in VOICE_TYPES]
    per_bit = lambda: dict.fromkeys(BITS, 0)
    counts = {"voice_rooms": len(rooms), "ordinary_member_cannot_start_music": 0, "ordinary_member_lacks": per_bit(),
              "lacks_by_explicit_everyone_deny": per_bit(), "lacks_by_base_permission": per_bit(),
              "rooms_with_a_role_deny": per_bit(), "rooms_a_role_opens": 0, "rooms_closed_to_a_role": 0}
    rows = []
    for room in rooms:
        found = classify(guild_id, roles, room)
        counts["ordinary_member_cannot_start_music"] += bool(found["lacks"])
        for field, total in (("lacks", "ordinary_member_lacks"), ("explicit_deny", "lacks_by_explicit_everyone_deny"),
                             ("base_missing", "lacks_by_base_permission"), ("role_deny", "rooms_with_a_role_deny")):
            for name in found[field]:
                counts[total][name] += 1
        counts["rooms_a_role_opens"] += bool(found["opened_by_roles"])
        counts["rooms_closed_to_a_role"] += bool(found["closed_to_roles"])
        if key and (found["lacks"] or found["role_deny"] or found["closed_to_roles"]):
            rows.append({"room": digest(key, room["id"]), **found})
    return counts, sorted(rows, key=lambda row: row["room"])


def digest(key, room_id):
    return hmac.new(bytes.fromhex(key), room_id.encode(), hashlib.sha256).hexdigest()


def reconcile(key, rows, room_ids):
    """The rows a key holder can name: each matching room ID with its row."""
    by_digest = {row["room"]: row for row in rows}
    return [{**by_digest[digest(key, room_id)], "room": room_id} for room_id in room_ids if digest(key, room_id) in by_digest]


def read(opener, token, path):
    request = urllib.request.Request(f"https://discord.com/api/v10{path}",
                                     headers={"Authorization": f"Bot {token}", "User-Agent": "two-bot-next music room audit"})
    with opener.open(request, timeout=10) as response:
        body = read_with_overflow(response, READ_LIMIT)
    if len(body) > READ_LIMIT:
        raise ValueError("read too large")
    return decode_json(body.decode("utf-8"))


def main():
    key = os.environ.get("AUDIT_MAPPING_KEY", "")
    if len(sys.argv) == 3 and sys.argv[1] == "reconcile":
        if not KEY.fullmatch(key):
            sys.exit("AUDIT_MAPPING_KEY must be 64 hex characters")
        rows = decode_json(Path(sys.argv[2]).read_text())
        ids = [line.strip() for line in sys.stdin if SNOWFLAKE.fullmatch(line.strip())]
        print(json.dumps(reconcile(key, rows, ids), indent=2, sort_keys=True))
        return
    token, guild_id = os.environ.get("AUDIT_BOT_TOKEN", ""), os.environ.get("AUDIT_GUILD_ID", "")
    mapping = os.environ.get("AUDIT_MAPPING_PATH", "")
    if not token or not guild_id.isdigit():
        sys.exit("AUDIT_BOT_TOKEN and AUDIT_GUILD_ID are required")
    if bool(key) != bool(mapping) or key and not KEY.fullmatch(key):
        sys.exit("AUDIT_MAPPING_KEY (64 hex) and AUDIT_MAPPING_PATH go together")
    opener = no_redirect_opener()
    try:
        counts, rows = audit(guild_id, read(opener, token, f"/guilds/{guild_id}/roles"),
                             read(opener, token, f"/guilds/{guild_id}/channels"), key or None)
    except Exception as error:
        sys.exit(f"audit failed: {type(error).__name__}")
    if mapping:
        Path(mapping).write_text(json.dumps(rows, indent=2, sort_keys=True))
    print(json.dumps({**counts, "mapping_rows": len(rows)} if mapping else counts, sort_keys=True))


if __name__ == "__main__":
    main()
