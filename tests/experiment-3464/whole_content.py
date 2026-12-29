"""One real gateway run. Check the stored sequences, including each member of a batch."""

from collections import Counter
from collections.abc import Callable

from events import APP, Case, GUILD
from replay_data import Event, Payload

# Message create and edit and AutoMod actions use selected fields. The
# thread delta is tested separately because a dispatch can have many rows.
WHOLE = """
GUILD_MEMBER_ADD GUILD_MEMBER_UPDATE GUILD_MEMBER_REMOVE GUILD_BAN_ADD GUILD_BAN_REMOVE
PRESENCE_UPDATE VOICE_STATE_UPDATE MESSAGE_REACTION_ADD MESSAGE_REACTION_REMOVE
MESSAGE_POLL_VOTE_ADD MESSAGE_POLL_VOTE_REMOVE GUILD_SCHEDULED_EVENT_USER_ADD
GUILD_SCHEDULED_EVENT_USER_REMOVE THREAD_MEMBER_UPDATE MESSAGE_DELETE
CHANNEL_CREATE CHANNEL_UPDATE CHANNEL_DELETE THREAD_UPDATE THREAD_DELETE
VOICE_CHANNEL_STATUS_UPDATE STAGE_INSTANCE_CREATE STAGE_INSTANCE_UPDATE STAGE_INSTANCE_DELETE
GUILD_SCHEDULED_EVENT_CREATE GUILD_SCHEDULED_EVENT_UPDATE GUILD_SCHEDULED_EVENT_DELETE
AUTO_MODERATION_RULE_CREATE AUTO_MODERATION_RULE_UPDATE AUTO_MODERATION_RULE_DELETE
INTEGRATION_CREATE INTEGRATION_UPDATE INTEGRATION_DELETE MESSAGE_DELETE_BULK
GUILD_ROLE_CREATE GUILD_ROLE_UPDATE GUILD_ROLE_DELETE GUILD_SOUNDBOARD_SOUND_CREATE
GUILD_SOUNDBOARD_SOUND_UPDATE GUILD_SOUNDBOARD_SOUND_DELETE INVITE_CREATE INVITE_DELETE
GUILD_UPDATE GUILD_EMOJIS_UPDATE GUILD_STICKERS_UPDATE GUILD_SOUNDBOARD_SOUNDS_UPDATE
""".split()


def check(cases: list[Case], send: Callable[[Event], int], stored: Callable[[], str]):
    expected: Counter[tuple[str, int]] = Counter()
    for kind in WHOLE:
        case = next(c for c in cases if c.event[0] == kind)
        if kind in ("MESSAGE_DELETE", "THREAD_DELETE"):
            # A deletion has no author or owner. The store attributes it from
            # the original creation, which has its own ID-based key.
            send(next(event for event in case.before if event[1]["id"] == case.event[1]["id"]))
        if kind == "INVITE_DELETE":
            # Only known inviters permit comparison. Establish the witness.
            for event in case.before:
                expected[event[0], send(event)] += 1
        for value in ("first", "second"):
            data: Payload = {**case.event[1], "future_field": {"value": value}}
            expected[kind, send((kind, data))] += 1
            send((kind, dict(reversed(data.items()))))

    # The unchanged neighbor stays in the same batch. Removals are scalar IDs,
    # so a different ID is the only possible change to a removed member's entry.
    delta = "THREAD_MEMBERS_UPDATE"
    first = "1660000000000000001"
    for index in range(2):
        member: Payload = {"join_timestamp": "2026-01-01T00:00:00+00:00", "flags": 0}
        batch: Payload = {"guild_id": GUILD, "id": "1660000000000000002", "member_count": 2,
                          "added_members": [{**member, "user_id": first, "future_field": index},
                                            {**member, "user_id": APP}],
                          "removed_member_ids": [str(1660000000000000003 + index)]}
        seq = send((delta, batch))
        expected["THREAD_MEMBER_ADD", seq] += 2 - index
        expected["THREAD_MEMBER_REMOVE", seq] += 1
        send((delta, batch))

    actual: Counter[tuple[str, int]] = Counter()
    for line in stored().splitlines():
        event_type, key = line.split("|")
        if event_type in WHOLE or event_type in ("THREAD_MEMBER_ADD", "THREAD_MEMBER_REMOVE"):
            # Every compared key includes :guild:session-hash:sequence.
            seq = int(key.split(f":{GUILD}:", 1)[1].split(":")[1])
            actual[event_type, seq] += 1
    if actual != expected:
        raise AssertionError(f"missing {expected - actual}, extra {actual - expected}")
