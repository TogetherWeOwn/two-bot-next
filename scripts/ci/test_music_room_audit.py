import unittest

from music_room_audit import audit, reconcile

GUILD = "100"
VIEW, CONNECT, APP_COMMANDS = 1 << 10, 1 << 20, 1 << 31
EVERYONE = str(VIEW | CONNECT | APP_COMMANDS)
KEY = "ab" * 32
NONE = {"view_channel": 0, "connect": 0, "use_application_commands": 0}


def room(channel_id, channel_type=2, *overwrites):
    return {"id": channel_id, "type": channel_type, "permission_overwrites": list(overwrites)}


def overwrite(target, kind=0, deny=0, allow=0):
    return {"id": target, "type": kind, "deny": str(deny), "allow": str(allow)}


class MusicRoomAudit(unittest.TestCase):
    def test_counts_rooms_closed_to_an_ordinary_member_and_role_denials_only(self):
        channels = [
            room("1"),
            room("2", 13, overwrite(GUILD, deny=APP_COMMANDS)),
            room("3", 2, overwrite(GUILD, deny=VIEW), overwrite("7", allow=VIEW)),
            room("4", 2, overwrite("7", deny=APP_COMMANDS), overwrite("555", kind=1, deny=int(EVERYONE))),
            room("5", 0, overwrite(GUILD, deny=int(EVERYONE))),
        ]
        roles = [{"id": GUILD, "permissions": EVERYONE}, {"id": "7", "permissions": "0"}]
        counts, rows = audit(GUILD, roles, channels)
        self.assertEqual(counts, {
            "voice_rooms": 4,
            "ordinary_member_cannot_start_music": 2,
            "ordinary_member_lacks": {**NONE, "view_channel": 1, "use_application_commands": 1},
            "lacks_by_explicit_everyone_deny": {**NONE, "view_channel": 1, "use_application_commands": 1},
            "lacks_by_base_permission": NONE,
            "rooms_with_a_role_deny": {**NONE, "use_application_commands": 1},
            "rooms_a_role_opens": 1,
            "rooms_closed_to_a_role": 1,
        })
        self.assertEqual(rows, [], "no key, no mapping")

    def test_a_bit_the_server_never_grants_is_base_not_explicit_and_a_role_can_supply_it(self):
        roles = [{"id": GUILD, "permissions": str(VIEW | CONNECT)}, {"id": "8", "permissions": str(APP_COMMANDS)},
                 {"id": "9", "permissions": str(APP_COMMANDS), "managed": True}]
        counts, _ = audit(GUILD, roles, [room("1"), room("2", 2, overwrite(GUILD, allow=APP_COMMANDS))])
        self.assertEqual([counts["ordinary_member_cannot_start_music"], counts["lacks_by_base_permission"]["use_application_commands"],
                          counts["lacks_by_explicit_everyone_deny"]["use_application_commands"], counts["rooms_a_role_opens"]], [1, 1, 0, 1])

    def test_a_role_overwrite_deny_closes_the_room_to_its_holders_but_an_allow_on_another_role_does_not_reopen_it(self):
        roles = [{"id": GUILD, "permissions": EVERYONE}, {"id": "7", "permissions": "0"}, {"id": "8", "permissions": "0"}]
        counts, _ = audit(GUILD, roles, [room("1", 2, overwrite("7", deny=CONNECT), overwrite("8", allow=CONNECT))])
        self.assertEqual([counts["ordinary_member_cannot_start_music"], counts["rooms_closed_to_a_role"],
                          counts["rooms_with_a_role_deny"]["connect"]], [0, 1, 1])

    def test_the_mapping_names_rooms_only_for_a_key_holder(self):
        roles = [{"id": GUILD, "permissions": EVERYONE}]
        channels = [room("200000000000000001"), room("200000000000000002", 2, overwrite(GUILD, deny=APP_COMMANDS))]
        counts, rows = audit(GUILD, roles, channels, KEY)
        self.assertEqual(len(rows), 1, "only exception rooms get a row")
        self.assertNotIn("200000000000000002", repr(rows))
        self.assertEqual(rows[0]["explicit_deny"], ["use_application_commands"])
        named = reconcile(KEY, rows, ["200000000000000001", "200000000000000002"])
        self.assertEqual([row["room"] for row in named], ["200000000000000002"])
        self.assertEqual(reconcile("cd" * 32, rows, ["200000000000000002"]), [], "another key matches nothing")

    def test_output_names_no_room_role_or_member(self):
        channels = [{"id": "999", "name": "secret room", "type": 2,
                     "permission_overwrites": [overwrite("555", kind=1), overwrite(GUILD, deny=VIEW)]}]
        counts, rows = audit(GUILD, [{"id": GUILD, "permissions": EVERYONE}, {"id": "777", "permissions": "0"}], channels, KEY)
        for value in ("999", "secret room", "555", "777", GUILD):
            self.assertNotIn(value, repr(counts) + repr(rows))


if __name__ == "__main__":
    unittest.main()
