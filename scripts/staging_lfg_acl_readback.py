"""Verify the private LFG staging fixture through a staging-only Discord bot."""

import json
import os
from pathlib import Path
import re
import sys

from staging_automation_read_smoke import STAGING_GUILD_ID, is_snowflake
from staging_help_embed_smoke import SmokeFail, call_json, check_identity, make_transport
from staging_voice_synthetic import effective_permissions

VIEW = 1 << 10
REQUIRED = VIEW | (1 << 11) | (1 << 16)
BITS = {"ViewChannel": VIEW, "SendMessages": 1 << 11, "ReadMessageHistory": 1 << 16}


def decode(bits):
    return {name: bool(bits & bit) for name, bit in BITS.items()}


def decimal_bits(value):
    if not isinstance(value, str) or not re.fullmatch(r"[0-9]{1,20}", value):
        raise SmokeFail("Discord returned invalid permission bits")
    return int(value)


def readback(transport, channel_id):
    if not is_snowflake(channel_id):
        raise SmokeFail("channel_id must be a Discord snowflake")
    guild = STAGING_GUILD_ID
    bot = check_identity(transport, guild)
    channel = call_json(transport, "GET", f"/channels/{channel_id}")
    if (channel["id"] != channel_id or channel.get("guild_id") != guild
            or type(channel.get("type")) is not int or channel["type"] != 0
            or channel.get("name") != "qa-lfg-private"):
        raise SmokeFail("target is not the private LFG text fixture in TWO Staging")

    overwrites = {}
    for row in channel["permission_overwrites"]:
        kind, target = row["type"], row["id"]
        if type(kind) is not int or kind not in (0, 1) or not is_snowflake(target):
            raise SmokeFail("Discord returned an invalid overwrite target")
        allow, deny = decimal_bits(row["allow"]), decimal_bits(row["deny"])
        if (kind, target) in overwrites or allow & deny:
            raise SmokeFail("Discord returned conflicting overwrite bits")
        overwrites[kind, target] = (allow, deny)
    everyone = (0, guild)
    if not overwrites.get(everyone, (0, 0))[1] & VIEW:
        raise SmokeFail("@everyone must explicitly deny ViewChannel")

    member = call_json(transport, "GET", f"/guilds/{guild}/members/{bot}")
    roles = call_json(transport, "GET", f"/guilds/{guild}/roles")
    bot_roles = member["roles"]
    role_ids = {row["id"] for row in roles}
    if (member["user"]["id"] != bot or not isinstance(bot_roles, list)
            or not {guild, *bot_roles}.issubset(role_ids)
            or len(role_ids) != len(roles)):
        raise SmokeFail("Discord returned inconsistent bot membership or roles")
    for row in roles:
        decimal_bits(row["permissions"])

    def effective(member_id, member_roles):
        bits = effective_permissions(guild, member_id, member_roles, roles,
                                     channel["permission_overwrites"])
        return bits & REQUIRED if bits & VIEW else 0

    def explicitly_grants(target):
        return overwrites.get(target, (0, 0))[0] & REQUIRED == REQUIRED

    bot_targets = [(1, bot), *((0, role) for role in bot_roles)]
    bot_grant = next((target for target in bot_targets if explicitly_grants(target)), None)
    if bot_grant is None or effective(bot, bot_roles) != REQUIRED:
        raise SmokeFail("bot must have an explicit grant and effective View, Send and Read History")
    # "0" models a member without a member-specific overwrite.
    if effective("0", ()):
        raise SmokeFail("@everyone retains effective channel access")
    staff = {target for target in overwrites if target[0] == 0 and target != everyone
             and target not in bot_targets and target[1] in role_ids
             and explicitly_grants(target) and effective("0", (target[1],)) == REQUIRED}
    if not staff:
        raise SmokeFail("no separate staff role has effective View, Send and Read History")
    if any(allow & VIEW and target not in staff and target not in bot_targets
           for target, (allow, _) in overwrites.items()):
        raise SmokeFail("an unrelated overwrite grants ViewChannel")

    rows = []
    for target, (allow, deny) in overwrites.items():
        kind, target_id = target
        row = {"id": target_id, "type": ("role", "member")[kind],
               "allow": str(allow), "deny": str(deny),
               "allow_decoded": decode(allow), "deny_decoded": decode(deny)}
        if target == everyone:
            row["effective_everyone"] = decode(0)
        if target == bot_grant:
            row["effective_bot"] = decode(REQUIRED)
        if target in staff:
            row["effective_staff_role"] = decode(REQUIRED)
        rows.append(row)
    return {"id": channel_id, "type": channel["type"], "guild_id": guild,
            "permission_overwrites": rows}


def main():
    try:
        dispatch = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
        channel_id = dispatch["inputs"]["channel_id"]
        token = os.environ.get("STAGING_VOICE_MOVE_OBSERVER_TOKEN")
        if not token:
            raise SmokeFail("staging observer credentials are unavailable")
        report = readback(make_transport(token), channel_id)
        # This repository's Actions logs are public. Keep the fixture ID and
        # individual member overwrite IDs in the protected dispatch context.
        print(f"::add-mask::{channel_id}", flush=True)
        for row in report["permission_overwrites"]:
            if row["type"] == "member":
                print(f"::add-mask::{row['id']}", flush=True)
        print(json.dumps(report, indent=2))
    except SmokeFail as error:
        print(f"Readback refused: {error}", file=sys.stderr)
        return 1
    except (OSError, KeyError, TypeError, ValueError, RecursionError):
        print("Readback refused: malformed dispatch or Discord response", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
