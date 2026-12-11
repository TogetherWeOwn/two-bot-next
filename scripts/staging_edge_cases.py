#!/usr/bin/env python3

import json
from pathlib import Path

MANAGE_SERVER_DENIAL = (
    "You need the Manage Server permission to use this command. "
    "Ask a server admin to grant it."
)
TIMEOUT_REASON_PREFIX = "interactions endpoint did not respond ("
UNRANKED_LABEL = "Rank **Unranked** (no XP recorded)"
GENERIC_FAILURE_PREFIX = "Something went wrong (ref "

PERMISSION_DENIED = "permission_denied"
INTERACTION_TIMEOUT = "interaction_timeout"
EMPTY_RANK = "empty_rank"
GENERIC_FAILURE = "generic_failure"

FIXTURES_PATH = Path(__file__).resolve().parent / "fixtures" / "staging_edge_cases.json"


def load_pack(path=None):
    with open(path or FIXTURES_PATH, encoding="utf-8") as handle:
        pack = json.load(handle)
    if not isinstance(pack, dict) or not isinstance(pack.get("cases"), list):
        raise ValueError("edge-case pack must be an object with a cases list")
    return pack


def classify_observation(observation):
    if not isinstance(observation, dict):
        return GENERIC_FAILURE
    reply = observation.get("reply")
    reason = observation.get("reason")
    if not isinstance(reply, str):
        reply = ""
    if not isinstance(reason, str):
        reason = ""
    if UNRANKED_LABEL in reply:
        return EMPTY_RANK
    if reply == MANAGE_SERVER_DENIAL:
        return PERMISSION_DENIED
    if reason.startswith(TIMEOUT_REASON_PREFIX):
        return INTERACTION_TIMEOUT
    return GENERIC_FAILURE


def classify_pack(pack=None):
    pack = pack if pack is not None else load_pack()
    if not isinstance(pack, dict) or not isinstance(pack.get("cases"), list):
        raise ValueError("edge-case pack must be an object with a cases list")
    rows = []
    for case in pack["cases"]:
        if not isinstance(case, dict) or "name" not in case:
            raise ValueError("edge-case pack case must be an object with a name")
        rows.append((case["name"], classify_observation(case.get("observation")),
                     case.get("expected_outcome")))
    return rows
