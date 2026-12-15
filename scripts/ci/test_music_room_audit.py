import unittest

from music_room_audit import audit

GUILD = "100"
EVERYONE = str((1 << 10) | (1 << 20) | (1 << 31))
APP_COMMANDS = str(1 << 31)


def room(channel_type=2, *overwrites):
    return {"type": channel_type, "permission_overwrites": list(overwrites)}


def overwrite(target, kind=0, deny="0", allow="0"):
    return {"id": target, "type": kind, "deny": deny, "allow": allow}


class MusicRoomAudit(unittest.TestCase):
    def test_counts_rooms_closed_to_an_ordinary_member_and_role_denials_only(self):
        channels = [
            room(),
            room(13, overwrite(GUILD, deny=APP_COMMANDS)),
            room(2, overwrite(GUILD, deny=str(1 << 10)), overwrite("7", allow=str(1 << 10))),
            room(2, overwrite("7", deny=APP_COMMANDS), overwrite("555", kind=1, deny=EVERYONE)),
            room(0, overwrite(GUILD, deny=EVERYONE)),
        ]
        self.assertEqual(audit(GUILD, [{"id": GUILD, "permissions": EVERYONE}], channels), {
            "voice_rooms": 4,
            "ordinary_member_cannot_start_music": 2,
            "ordinary_member_lacks": {"view_channel": 1, "connect": 0, "use_application_commands": 1},
            "rooms_with_a_role_deny": {"view_channel": 0, "connect": 0, "use_application_commands": 1},
        })

    def test_an_everyone_allow_restores_a_bit_the_base_role_lacks(self):
        roles = [{"id": GUILD, "permissions": str(1 << 10)}]
        channels = [room(2, overwrite(GUILD, allow=str((1 << 20) | (1 << 31))))]
        self.assertEqual(audit(GUILD, roles, channels)["ordinary_member_cannot_start_music"], 0)

    def test_output_names_no_room_role_or_member(self):
        channels = [{"id": "999", "name": "secret room", "type": 2, "permission_overwrites": [overwrite("555", kind=1)]}]
        text = repr(audit(GUILD, [{"id": GUILD, "permissions": EVERYONE}], channels))
        for value in ("999", "secret room", "555", GUILD):
            self.assertNotIn(value, text)


if __name__ == "__main__":
    unittest.main()
