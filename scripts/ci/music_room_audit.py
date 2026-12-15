#!/usr/bin/env python3
"""Read-only count of staging voice rooms where an ordinary member cannot start music.

An ordinary member holds only @everyone. Music needs View Channel, Connect and Use Application
Commands in the room. The output holds counts only: no room, role or member identifier, and
member overwrites are never read.
"""
import json
import os
import sys
import urllib.request
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json, no_redirect_opener, read_with_overflow

ADMINISTRATOR = 1 << 3
BITS = {"view_channel": 1 << 10, "connect": 1 << 20, "use_application_commands": 1 << 31}
VOICE_TYPES = (2, 13)
READ_LIMIT = 4 * 1024 * 1024


def audit(guild_id, roles, channels):
    everyone = int(next(role["permissions"] for role in roles if role["id"] == guild_id))
    rooms = [channel for channel in channels if channel.get("type") in VOICE_TYPES]
    lacks = dict.fromkeys(BITS, 0)
    role_denies = dict.fromkeys(BITS, 0)
    closed = 0
    for room in rooms:
        overwrites = [overwrite for overwrite in room.get("permission_overwrites") or [] if int(overwrite["type"]) == 0]
        allowed = everyone
        for overwrite in overwrites:
            if overwrite["id"] == guild_id:
                allowed = (allowed & ~int(overwrite["deny"])) | int(overwrite["allow"])
        if everyone & ADMINISTRATOR:
            allowed = sum(BITS.values())
        missing = [name for name, bit in BITS.items() if not allowed & bit]
        closed += bool(missing)
        for name in missing:
            lacks[name] += 1
        for name, bit in BITS.items():
            role_denies[name] += any(overwrite["id"] != guild_id and int(overwrite["deny"]) & bit for overwrite in overwrites)
    return {"voice_rooms": len(rooms), "ordinary_member_cannot_start_music": closed,
            "ordinary_member_lacks": lacks, "rooms_with_a_role_deny": role_denies}


def read(opener, token, path):
    request = urllib.request.Request(f"https://discord.com/api/v10{path}",
                                     headers={"Authorization": f"Bot {token}", "User-Agent": "two-bot-next music room audit"})
    with opener.open(request, timeout=10) as response:
        body = read_with_overflow(response, READ_LIMIT)
    if len(body) > READ_LIMIT:
        raise ValueError("read too large")
    return decode_json(body.decode("utf-8"))


def main():
    token, guild_id = os.environ.get("AUDIT_BOT_TOKEN", ""), os.environ.get("AUDIT_GUILD_ID", "")
    if not token or not guild_id.isdigit():
        sys.exit("AUDIT_BOT_TOKEN and AUDIT_GUILD_ID are required")
    opener = no_redirect_opener()
    try:
        result = audit(guild_id, read(opener, token, f"/guilds/{guild_id}/roles"), read(opener, token, f"/guilds/{guild_id}/channels"))
    except Exception as error:
        sys.exit(f"audit failed: {type(error).__name__}")
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
