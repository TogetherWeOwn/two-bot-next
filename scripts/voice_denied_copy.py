#!/usr/bin/env python3

import json
from pathlib import Path

CREATE_MEMBER_DENIAL = "You need Manage Channels to use /create."
CREATE_BOT_DENIAL = (
    "I cannot create channels here: I need Manage Channels. "
    "Tell an admin to fix my permissions."
)
CREATE_REQUIRED_ROLE = (
    "You need the server's required role to use voice-room commands."
)
CREATE_COMMAND_RESTRICTED = (
    "You do not have a role that may use this command here."
)
JOIN_NOT_OCCUPANT = "Only room occupants can start a vote."
JOIN_NOT_A_ROOM = "That member is not in a temporary voice room."
JOIN_NOT_IN_ROOM = "You need to be in the room to use this command."
MOVE_BOT_DENIED_LINE = (
    "Discord access denied; suspend until permissions change"
)
MOVE_BOT_DENIED_PREFIX = "channel <#"
GENERIC_FAILURE_PREFIX = "Something went wrong (ref "

CREATE_MEMBER_DENIED = "create_member_denied"
CREATE_BOT_DENIED = "create_bot_denied"
CREATE_REQUIRED_ROLE_OUTCOME = "create_required_role"
CREATE_COMMAND_RESTRICTED_OUTCOME = "create_command_restricted"
JOIN_NOT_OCCUPANT_OUTCOME = "join_not_occupant"
JOIN_NOT_A_ROOM_OUTCOME = "join_not_a_room"
JOIN_NOT_IN_ROOM_OUTCOME = "join_not_in_room"
MOVE_BOT_DENIED = "move_bot_denied"
GENERIC_FAILURE = "generic_failure"

EXACT_REPLIES = {
    CREATE_MEMBER_DENIED: CREATE_MEMBER_DENIAL,
    CREATE_BOT_DENIED: CREATE_BOT_DENIAL,
    CREATE_REQUIRED_ROLE_OUTCOME: CREATE_REQUIRED_ROLE,
    CREATE_COMMAND_RESTRICTED_OUTCOME: CREATE_COMMAND_RESTRICTED,
    JOIN_NOT_OCCUPANT_OUTCOME: JOIN_NOT_OCCUPANT,
    JOIN_NOT_A_ROOM_OUTCOME: JOIN_NOT_A_ROOM,
    JOIN_NOT_IN_ROOM_OUTCOME: JOIN_NOT_IN_ROOM,
}

FIXTURES_PATH = Path(__file__).resolve().parent / "fixtures" / "voice_denied_copy.json"


def load_pack(path=None):
    with open(path or FIXTURES_PATH, encoding="utf-8") as handle:
        pack = json.load(handle)
    if not isinstance(pack, dict) or not isinstance(pack.get("cases"), list):
        raise ValueError("denied-copy pack must be an object with a cases list")
    return pack


def classify_observation(observation):
    if not isinstance(observation, dict):
        return GENERIC_FAILURE
    reply = observation.get("reply")
    if not isinstance(reply, str):
        reply = ""
    for outcome, exact in EXACT_REPLIES.items():
        if reply == exact:
            return outcome
    if reply.startswith(MOVE_BOT_DENIED_PREFIX) and MOVE_BOT_DENIED_LINE in reply:
        return MOVE_BOT_DENIED
    return GENERIC_FAILURE


def classify_pack(pack=None):
    pack = pack if pack is not None else load_pack()
    if not isinstance(pack, dict) or not isinstance(pack.get("cases"), list):
        raise ValueError("denied-copy pack must be an object with a cases list")
    rows = []
    for case in pack["cases"]:
        if not isinstance(case, dict) or "name" not in case:
            raise ValueError("denied-copy pack case must be an object with a name")
        rows.append((case["name"], classify_observation(case.get("observation")),
                     case.get("expected_outcome")))
    return rows
