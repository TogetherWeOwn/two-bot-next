"""Offline tests for the staging LFG permission readback."""

import json
import unittest

from staging_lfg_acl_readback import REQUIRED, STAGING_GUILD_ID, VIEW, SmokeFail, readback

GUILD = STAGING_GUILD_ID
CHANNEL, BOT, STAFF, BOT_ROLE = "101", "102", "103", "104"


def overwrite(target, kind, allow=0, deny=0):
    return {"id": target, "type": kind, "allow": str(allow), "deny": str(deny)}


class ReadbackTest(unittest.TestCase):
    def setUp(self):
        self.overwrites = [
            overwrite(GUILD, 0, deny=VIEW),
            overwrite(STAFF, 0, allow=REQUIRED),
            overwrite(BOT_ROLE, 0, allow=REQUIRED),
        ]
        self.channel = {"id": CHANNEL, "guild_id": GUILD, "type": 0,
                        "name": "qa-lfg-private", "topic": "do not print",
                        "permission_overwrites": self.overwrites}
        self.responses = {
            "/users/@me": {"id": BOT, "bot": True},
            "/users/@me/guilds": [{"id": GUILD}],
            f"/channels/{CHANNEL}": self.channel,
            f"/guilds/{GUILD}/members/{BOT}": {"user": {"id": BOT}, "roles": [BOT_ROLE]},
            f"/guilds/{GUILD}/roles": [{"id": role, "permissions": "0"}
                                       for role in (GUILD, STAFF, BOT_ROLE)],
        }
        self.requests = []

    def transport(self, method, path, payload=None):
        self.assertEqual(method, "GET")
        self.assertIsNone(payload)
        self.requests.append(path)
        return 200, json.dumps(self.responses[path]).encode()

    def test_reads_only_staging_metadata_and_decodes_effective_permissions(self):
        for bot_overwrite in (overwrite(BOT_ROLE, 0, allow=REQUIRED),
                              overwrite(BOT, 1, allow=REQUIRED)):
            with self.subTest(bot_overwrite=bot_overwrite):
                self.overwrites[-1] = bot_overwrite
                self.requests.clear()
                report = readback(self.transport, CHANNEL)
                self.assertEqual(self.requests, list(self.responses))
                self.assertEqual(set(report), {"id", "guild_id", "type", "permission_overwrites"})
                everyone, staff, bot = report["permission_overwrites"]
                self.assertTrue(everyone["deny_decoded"]["ViewChannel"])
                self.assertEqual(list(everyone["effective_everyone"].values()), [False] * 3)
                self.assertEqual(list(staff["effective_staff_role"].values()), [True] * 3)
                self.assertEqual(list(bot["effective_bot"].values()), [True] * 3)

    def test_bad_dispatch_and_nonstaging_identity_stop_before_channel_read(self):
        with self.assertRaisesRegex(SmokeFail, "snowflake"):
            readback(self.transport, "../channels")
        self.assertEqual(self.requests, [])
        self.responses["/users/@me/guilds"].append({"id": "105"})
        with self.assertRaisesRegex(SmokeFail, "exactly the staging guild"):
            readback(self.transport, CHANNEL)
        self.assertEqual(self.requests, ["/users/@me", "/users/@me/guilds"])

    def test_requires_an_explicit_everyone_view_denial(self):
        self.overwrites.pop(0)
        with self.assertRaisesRegex(SmokeFail, "@everyone must explicitly deny"):
            readback(self.transport, CHANNEL)

    def test_rejects_a_member_deny_that_masks_the_bot_role_grant(self):
        self.overwrites.append(overwrite(BOT, 1, deny=1 << 16))
        with self.assertRaisesRegex(SmokeFail, "effective View, Send and Read History"):
            readback(self.transport, CHANNEL)


if __name__ == "__main__":
    unittest.main()
