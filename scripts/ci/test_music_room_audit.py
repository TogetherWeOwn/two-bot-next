from contextlib import redirect_stderr, redirect_stdout
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import urllib.request
from pathlib import Path

from music_room_audit import Incomplete, audit, complete, main, reconcile, seal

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
            "raw_role_overwrite_denies": {**NONE, "use_application_commands": 1},
            "effective_rooms_a_role_opens": 1,
            "effective_rooms_closed_to_a_role": 1,
            "member_roles": 1,
            "bot_roles_left_out": 0,
        })
        self.assertEqual(rows, [], "no key, no mapping")

    def test_a_bit_the_server_never_grants_is_base_not_explicit_and_a_role_can_supply_it(self):
        roles = [{"id": GUILD, "permissions": str(VIEW | CONNECT)}, {"id": "8", "permissions": str(APP_COMMANDS)}]
        counts, _ = audit(GUILD, roles, [room("1"), room("2", 2, overwrite(GUILD, allow=APP_COMMANDS))])
        self.assertEqual([counts["ordinary_member_cannot_start_music"], counts["lacks_by_base_permission"]["use_application_commands"],
                          counts["lacks_by_explicit_everyone_deny"]["use_application_commands"], counts["effective_rooms_a_role_opens"]],
                         [1, 1, 0, 1])

    def test_a_managed_subscriber_role_alone_opens_and_closes_rooms_and_a_bot_role_changes_no_count(self):
        subscriber = {"id": "7", "permissions": str(APP_COMMANDS), "managed": True, "tags": {"integration_id": "400000000000000044"}}
        bot = {"id": "9", "permissions": str(APP_COMMANDS), "managed": True, "tags": {"bot_id": "400000000000000045"}}
        channels = [room("1"), room("2"), room("3", 2, overwrite(GUILD, allow=APP_COMMANDS), overwrite("7", deny=CONNECT))]
        base = [{"id": GUILD, "permissions": str(VIEW | CONNECT)}]
        counts, _ = audit(GUILD, base + [subscriber], channels)
        self.assertEqual([counts["effective_rooms_a_role_opens"], counts["effective_rooms_closed_to_a_role"],
                          counts["raw_role_overwrite_denies"]["connect"]], [2, 1, 1])
        bot_channels = [*channels, room("4", 2, overwrite("9", deny=int(EVERYONE)))]
        with_bot, _ = audit(GUILD, base + [subscriber, bot], bot_channels)
        without_bot, _ = audit(GUILD, base + [subscriber], [*channels, room("4")])
        self.assertEqual({**with_bot, "bot_roles_left_out": 0}, without_bot)
        self.assertEqual(with_bot["bot_roles_left_out"], 1)

    def test_a_raw_role_deny_counts_apart_from_whether_it_changes_access(self):
        roles = [{"id": GUILD, "permissions": EVERYONE}, {"id": "7", "permissions": "0"}]
        counts, _ = audit(GUILD, roles, [room("1", 2, overwrite(GUILD, deny=CONNECT), overwrite("7", deny=CONNECT))])
        self.assertEqual([counts["raw_role_overwrite_denies"]["connect"], counts["effective_rooms_closed_to_a_role"]], [1, 0])

    def test_a_role_overwrite_deny_closes_the_room_to_its_holders_but_an_allow_on_another_role_does_not_reopen_it(self):
        roles = [{"id": GUILD, "permissions": EVERYONE}, {"id": "7", "permissions": "0"}, {"id": "8", "permissions": "0"}]
        counts, _ = audit(GUILD, roles, [room("1", 2, overwrite("7", deny=CONNECT), overwrite("8", allow=CONNECT))])
        self.assertEqual([counts["ordinary_member_cannot_start_music"], counts["effective_rooms_closed_to_a_role"],
                          counts["raw_role_overwrite_denies"]["connect"]], [0, 1, 1])

    def test_missing_or_incomplete_permission_data_fails_instead_of_auditing_clean(self):
        everyone = {"id": GUILD, "permissions": EVERYONE}
        cases = {
            "no roles": ([], [room("1")]),
            "no @everyone": ([{"id": "7", "permissions": "0"}], [room("1")]),
            "role without permissions": ([everyone, {"id": "7"}], [room("1")]),
            "role repeats": ([everyone, everyone], [room("1")]),
            "no channels": ([everyone], []),
            "no voice rooms": ([everyone], [room("1", 0)]),
            "channel without type": ([everyone], [{"id": "1", "permission_overwrites": []}]),
            "room without overwrites": ([everyone], [{"id": "1", "type": 2}]),
            "overwrite without deny": ([everyone], [room("1", 2, {"id": GUILD, "type": 0, "allow": "0"})]),
            "overwrite for an unknown role": ([everyone], [room("1", 2, overwrite("7", deny=CONNECT))]),
            "not a list": ({"roles": []}, [room("1")]),
        }
        for name, (roles, channels) in cases.items():
            with self.subTest(name), self.assertRaises(Incomplete):
                audit(GUILD, roles, channels)

    def test_role_tags_that_are_not_discord_shaped_fail_and_valid_managed_tags_still_count(self):
        everyone = {"id": GUILD, "permissions": EVERYONE}
        denied = [room("1", 2, overwrite("7", deny=APP_COMMANDS))]
        for tags in ({"integration_id": "400000000000000001"}, {"premium_subscriber": None},
                     {"subscription_listing_id": "400000000000000001", "available_for_purchase": None}, {"guild_connections": None}):
            with self.subTest(tags):
                counts, _ = audit(GUILD, [everyone, {"id": "7", "permissions": "0", "managed": True, "tags": tags}], denied)
                self.assertEqual([counts["effective_rooms_closed_to_a_role"], counts["bot_roles_left_out"]], [1, 0])
        for bot_id in ("400000000000000001", str(2 ** 64 - 1)):
            counts, _ = audit(GUILD, [everyone, {"id": "7", "permissions": "0", "managed": True, "tags": {"bot_id": bot_id}}], denied)
            self.assertEqual([counts["effective_rooms_closed_to_a_role"], counts["bot_roles_left_out"]], [0, 1])
        for label, role in {
            "a null bot_id": {"managed": True, "tags": {"bot_id": None}},
            "a bot_id that is no ID": {"managed": True, "tags": {"bot_id": "bot"}},
            "a numeric integration_id": {"managed": True, "tags": {"integration_id": 400000000000000001}},
            "a zero bot_id": {"managed": True, "tags": {"bot_id": "0"}},
            "a zero-padded bot_id": {"managed": True, "tags": {"bot_id": "0" * 17}},
            "a bot_id with a leading zero": {"managed": True, "tags": {"bot_id": "0400000000000000001"}},
            "a bot_id past 64 bits": {"managed": True, "tags": {"bot_id": str(2 ** 64)}},
            "premium_subscriber set to true": {"managed": True, "tags": {"premium_subscriber": True}},
            "an unknown tag": {"managed": True, "tags": {"team_id": "400000000000000001"}},
            "tags that are a list": {"managed": True, "tags": ["bot_id"]},
            "a bot role that is not managed": {"managed": False, "tags": {"bot_id": "400000000000000001"}},
            "managed that is not a boolean": {"managed": "yes"},
        }.items():
            with self.subTest(label), self.assertRaises(Incomplete) as caught:
                audit(GUILD, [everyone, {"id": "7", "permissions": "0", **role}], denied)
            self.assertNotIn("400000000000000001", str(caught.exception))

    def test_the_mapping_names_rooms_only_for_a_key_holder_who_matches_every_row_once(self):
        roles = [{"id": GUILD, "permissions": EVERYONE}]
        ids = ["200000000000000001", "200000000000000002", "200000000000000003"]
        channels = [room(ids[0]), room(ids[1], 2, overwrite(GUILD, deny=APP_COMMANDS)), room(ids[2], 2, overwrite(GUILD, deny=VIEW))]
        _, rows = audit(GUILD, roles, channels, KEY)
        self.assertEqual(len(rows), 2, "only exception rooms get a row")
        self.assertNotIn(ids[1], repr(rows))
        named = reconcile(KEY, rows, ids)
        self.assertEqual(sorted(row["room"] for row in named), ids[1:])
        rejected = {
            "another key": ("cd" * 32, rows, ids),
            "a duplicate masks a missing room": (KEY, rows, [ids[1], ids[1]]),
            "a row left unmatched": (KEY, rows, ids[:2]),
            "a malformed line": (KEY, rows, [*ids, "room"]),
            "a repeated row": (KEY, [*rows, rows[0]], ids),
            "a malformed row": (KEY, [*rows, {"room": "x"}], ids),
            "a malformed key": ("ab", rows, ids),
            "a row with only its digest": (KEY, [{"room": row["room"]} for row in rows], ids),
            "a row that shows no exception": (KEY, [rows[0], {**rows[1], "lacks": [], "explicit_deny": [], "raw_role_deny": []}], ids),
            "a row whose causes disagree": (KEY, [rows[0], {**rows[1], "explicit_deny": []}], ids),
            "a row naming an unknown permission": (KEY, [rows[0], {**rows[1], "raw_role_deny": ["speak"]}], ids),
            "a row with an extra field": (KEY, [rows[0], {**rows[1], "name": "lobby"}], ids),
            "a row with a negative role count": (KEY, [rows[0], {**rows[1], "roles_that_close": -1}], ids),
            "a row with nested permission names": (KEY, [rows[0], {**rows[1], "lacks": [["view_channel"]]}], ids),
            "a row with a nested role count": (KEY, [rows[0], {**rows[1], "roles_that_open": {"count": 1}}], ids),
        }
        for name, args in rejected.items():
            with self.subTest(name), self.assertRaises(Incomplete) as caught:
                reconcile(*args)
            for secret in [*ids, *(row["room"] for row in rows)]:
                self.assertNotIn(secret, str(caught.exception))

    def test_a_row_claiming_access_a_single_role_cannot_change_names_no_room(self):
        roles = [{"id": GUILD, "permissions": EVERYONE}, {"id": "7", "permissions": "0"}]
        rid = "200000000000000001"
        _, rows = audit(GUILD, roles, [room(rid, 2, overwrite("7", deny=APP_COMMANDS))], KEY)
        self.assertEqual(reconcile(KEY, rows, [rid])[0]["room"], rid, "the audit's own row round-trips")
        closed = {**rows[0], "lacks": ["connect"], "base_missing": ["connect"]}
        for label, row in {
            "a closure without a raw role deny": {**rows[0], "raw_role_deny": []},
            "a room both opened and closed": {**rows[0], "roles_that_open": 1},
            "a closure where an ordinary member already cannot play": closed,
            "an opening where an ordinary member already can play": {**rows[0], "roles_that_close": 0, "roles_that_open": 1},
        }.items():
            with self.subTest(label), self.assertRaises(Incomplete):
                reconcile(KEY, [row], [rid])

    def test_only_the_same_runs_summary_shows_the_mapping_is_whole(self):
        roles = [{"id": GUILD, "permissions": str(VIEW | CONNECT)}, {"id": "7", "permissions": str(APP_COMMANDS)}]
        ids = ["200000000000000001", "200000000000000002", "200000000000000003"]
        channels = [room(ids[0]), room(ids[1], 2, overwrite(GUILD, deny=VIEW)), room(ids[2], 2, overwrite(GUILD, allow=APP_COMMANDS), overwrite("7", deny=CONNECT))]
        summary, rows = audit(GUILD, roles, channels, KEY)
        complete(KEY, rows, summary)
        self.assertEqual(len(reconcile(KEY, rows, ids)), 3)
        self.assertEqual(len(reconcile(KEY, rows[1:], ids)), 2, "matching alone cannot see a dropped row")
        counts = {name: value for name, value in summary.items() if name != "mapping_seal"}
        for label, key, mapping, totals in (
            ("a truncated mapping", KEY, rows[1:], summary), ("an empty mapping", KEY, [], summary),
            ("an altered count", KEY, rows, {**summary, "bot_roles_left_out": 1}),
            ("an altered row", KEY, [rows[0], {**rows[1], "roles_that_open": 2}, rows[2]], summary),
            ("an unsealed summary", KEY, rows, counts), ("an extra field", KEY, rows, {**summary, "note": 0}),
            ("another key", "cd" * 32, rows, summary), ("no summary", KEY, rows, None),
            ("a truncated mapping resealed", KEY, rows[1:], {**summary, "mapping_seal": seal(KEY, counts, rows[1:])}),
        ):
            with self.subTest(label), self.assertRaises(Incomplete) as caught:
                complete(key, mapping, totals)
            for secret in [*ids, *(row["room"] for row in rows), summary["mapping_seal"]]:
                self.assertNotIn(secret, str(caught.exception))
        clean, none = audit(GUILD, [{"id": GUILD, "permissions": EVERYONE}], [room(ids[0])], KEY)
        complete(KEY, none, clean)
        self.assertEqual(reconcile(KEY, none, []), [], "a server with no exception rooms reconciles to nothing")

    def test_another_run_with_the_same_key_and_totals_names_no_room(self):
        ids = ["200000000000000001", "200000000000000002"]

        def run(closed, member_roles):
            roles = [{"id": GUILD, "permissions": EVERYONE}, *({"id": str(7 + n), "permissions": "0"} for n in range(member_roles))]
            denies = [overwrite(role["id"], deny=APP_COMMANDS) for role in roles[1:]]
            return audit(GUILD, roles, [room(rid, 2, *(denies if rid == closed else [])) for rid in ids], KEY)

        summary, _ = run(ids[1], 1)
        for label, (other_summary, other) in {"another room": run(ids[0], 1), "two closing roles": run(ids[1], 2),
                                              "both": run(ids[0], 2)}.items():
            with self.subTest(label):
                self.assertEqual(other_summary["ordinary_member_cannot_start_music"], summary["ordinary_member_cannot_start_music"])
                self.assertEqual(other_summary["effective_rooms_closed_to_a_role"], summary["effective_rooms_closed_to_a_role"])
                with self.assertRaises(Incomplete):
                    complete(KEY, other, summary)

    def test_a_sealed_summary_its_mapping_could_not_produce_names_no_room(self):
        roles = [{"id": GUILD, "permissions": EVERYONE}, {"id": "7", "permissions": "0"}]
        summary, rows = audit(GUILD, roles, [room("200000000000000001", 2, overwrite("7", deny=CONNECT)),
                                             room("200000000000000002", 2, overwrite("7", deny=VIEW))], KEY)
        counts = {name: value for name, value in summary.items() if name != "mapping_seal"}
        merged = [{**rows[0], "raw_role_deny": ["view_channel", "connect"]}]
        for label, changed, mapping, error in (
            ("more roles than the server has", {}, [{**rows[0], "roles_that_close": 2}, rows[1]], "more roles than the server's member roles"),
            ("fewer rooms than rows", {"voice_rooms": 1}, rows, "more exception rooms than voice rooms"),
            ("counts the rows do not add up to", {"ordinary_member_cannot_start_music": 1}, rows, "disagree with the run's summary counts"),
            ("one row holding two rooms' causes", {}, merged, "the mapping's row count differs"),
            ("a missing count", {"voice_rooms": None}, rows, "not a keyed run's summary"),
        ):
            altered = {name: value for name, value in {**counts, **changed}.items() if value is not None}
            with self.subTest(label), self.assertRaisesRegex(Incomplete, error):
                complete(KEY, mapping, {**altered, "mapping_seal": seal(KEY, altered, mapping)})

    def test_a_resealed_summary_with_counts_audit_cannot_print_names_no_room_and_repeats_none_of_it(self):
        rid = "200000000000000001"
        roles = [{"id": GUILD, "permissions": EVERYONE}, {"id": "7", "permissions": "0"}]
        summary, rows = audit(GUILD, roles, [room(rid, 2, overwrite(GUILD, deny=CONNECT), overwrite("7", deny=CONNECT))], KEY)
        counts = {name: value for name, value in summary.items() if name != "mapping_seal"}

        def resealed(change, mapping=rows):
            altered = {**counts, **change}
            return mapping, {**altered, "mapping_seal": seal(KEY, altered, mapping)}

        complete(KEY, *resealed({}))
        self.assertEqual(reconcile(KEY, rows, [rid])[0]["raw_role_deny"], ["connect"], "a valid role denial still names its room")
        complete(KEY, *resealed({"voice_rooms": 1, "bot_roles_left_out": 0}))
        for label, change in {
            "a string row count": {"mapping_rows": f"room {rid}"},
            "a boolean row count": {"mapping_rows": True},
            "a float count": {"voice_rooms": 1.0},
            "a negative member role count": {"member_roles": -1},
            "a negative bot role count": {"bot_roles_left_out": -1},
            "no voice rooms": {"voice_rooms": 0},
            "more blocked rooms than rooms": {"voice_rooms": 1, "ordinary_member_cannot_start_music": 2},
            "a per-bit count above the rooms": {"ordinary_member_lacks": {**counts["ordinary_member_lacks"], "view_channel": 2}},
            "a per-bit count that is a string": {"raw_role_overwrite_denies": {**counts["raw_role_overwrite_denies"], "connect": rid}},
            "a per-bit count missing a bit": {"lacks_by_base_permission": {"view_channel": 0, "connect": 0}},
            "a raw role deny with no member roles": {"member_roles": 0},
        }.items():
            with self.subTest(label), self.assertRaises(Incomplete) as caught:
                complete(KEY, *resealed(change))
            self.assertNotIn(rid, str(caught.exception))
            self.assertNotIn("room 2", str(caught.exception))
        clean, empty = audit(GUILD, roles[:1], [room(rid)], KEY)
        complete(KEY, empty, clean)
        self.assertEqual([clean["member_roles"], empty], [0, []], "zero exceptions and zero member roles still reconcile")
        roomless = {name: value for name, value in clean.items() if name != "mapping_seal"} | {"voice_rooms": 0}
        with self.assertRaisesRegex(Incomplete, "more exception rooms than voice rooms"):
            complete(KEY, empty, {**roomless, "mapping_seal": seal(KEY, roomless, empty)})

    def test_rooms_and_roles_beyond_discords_server_limits_name_no_room_and_no_error_repeats_a_number(self):
        rid = "200000000000000001"
        roles = [{"id": GUILD, "permissions": EVERYONE}, {"id": "7", "permissions": "0"}]
        summary, rows = audit(GUILD, roles, [room(rid, 2, overwrite(GUILD, deny=CONNECT), overwrite("7", deny=CONNECT))], KEY)
        counts = {name: value for name, value in summary.items() if name != "mapping_seal"}

        def check(change, mapping=rows):
            altered = {**counts, **change}
            complete(KEY, mapping, {**altered, "mapping_seal": seal(KEY, altered, mapping)})

        for label, change in {"500 rooms": {"voice_rooms": 500}, "249 member roles": {"member_roles": 249},
                              "248 bot roles beside the one member role": {"bot_roles_left_out": 248}, "250 roles with @everyone": {"member_roles": 200, "bot_roles_left_out": 49}}.items():
            with self.subTest(label):
                check(change)
        for label, change in {
            "501 rooms": {"voice_rooms": 501}, "an ID as the room count": {"voice_rooms": int(rid)},
            "250 member roles": {"member_roles": 250}, "an ID as the member role count": {"member_roles": int(rid)},
            "250 bot roles": {"bot_roles_left_out": 250}, "an ID as the bot role count": {"bot_roles_left_out": int(rid)},
            "251 roles with @everyone": {"member_roles": 125, "bot_roles_left_out": 125},
            "an ID as the room and row counts": {"voice_rooms": int(rid), "mapping_rows": int(rid)},
            "500 rooms and 501 rows": {"voice_rooms": 500, "mapping_rows": 501},
        }.items():
            with self.subTest(label), self.assertRaises(Incomplete) as caught:
                check(change)
            self.assertIsNone(re.search(r"[0-9]", str(caught.exception)), "errors repeat no number")
        everyone = {"id": GUILD, "permissions": EVERYONE}
        many_roles = [everyone, *({"id": str(1000 + n), "permissions": "0"} for n in range(249))]
        self.assertEqual(audit(GUILD, many_roles, [room(rid)])[0]["member_roles"], 249)
        with self.assertRaises(Incomplete):
            audit(GUILD, [*many_roles, {"id": "2000", "permissions": "0"}], [room(rid)])
        many_rooms = [room(str(3000 + n)) for n in range(500)]
        self.assertEqual(audit(GUILD, [everyone], many_rooms)[0]["voice_rooms"], 500)
        with self.assertRaises(Incomplete):
            audit(GUILD, [everyone], [*many_rooms, room("4000")])

    def test_audit_and_reconcile_accept_the_same_room_ids(self):
        roles = [{"id": GUILD, "permissions": EVERYONE}]
        for rid in ("1", "200000000000000001", str(2 ** 64 - 1)):
            with self.subTest(rid):
                summary, rows = audit(GUILD, roles, [room(rid, 2, overwrite(GUILD, deny=VIEW))], KEY)
                complete(KEY, rows, summary)
                self.assertEqual(reconcile(KEY, rows, [rid])[0]["room"], rid)
        _, rows = audit(GUILD, roles, [room("1", 2, overwrite(GUILD, deny=VIEW))], KEY)
        for rid in ("0", "01", str(2 ** 64), "-1", "1.0"):
            with self.subTest(rid):
                with self.assertRaises(Incomplete):
                    audit(GUILD, roles, [room(rid, 2, overwrite(GUILD, deny=VIEW))], KEY)
                with self.assertRaises(Incomplete) as caught:
                    reconcile(KEY, rows, ["1", rid])
                self.assertEqual(str(caught.exception), "an input line is not a room ID")

    def test_reconcile_command_prints_rooms_only_for_the_runs_own_mapping(self):
        ids = ["200000000000000001", "200000000000000002"]
        roles = [{"id": GUILD, "permissions": EVERYONE}, {"id": "7", "permissions": "0"}]
        summary, rows = audit(GUILD, roles, [room(ids[0]), room(ids[1], 2, overwrite("7", deny=APP_COMMANDS))], KEY)
        _, other = audit(GUILD, roles, [room(ids[0], 2, overwrite("7", deny=APP_COMMANDS)), room(ids[1])], KEY)
        script = Path(__file__).with_name("music_room_audit.py")
        with tempfile.TemporaryDirectory() as folder:
            mapping, printed = Path(folder, "mapping.json"), Path(folder, "summary.json")
            printed.write_text(json.dumps(summary) + "\n")
            for mapping_rows, code, rooms in ((rows, 0, [ids[1]]), (other, 1, [])):
                mapping.write_text(json.dumps(mapping_rows))
                result = subprocess.run([sys.executable, "-I", script, "reconcile", mapping, printed], input="\n".join(ids),
                                        env={"AUDIT_MAPPING_KEY": KEY}, capture_output=True, text=True, check=False)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual([row["room"] for row in json.loads(result.stdout or "[]")], rooms)
                for secret in [*ids, KEY, summary["mapping_seal"], *(row["room"] for row in rows + other)]:
                    self.assertNotIn(secret, result.stderr)

    def test_preflight_tells_missing_from_malformed_and_repeats_no_input(self):
        token, guild = "MTAw.GsYnTh.c3ludGhldGlj", "100000000000000001"

        def run(env):
            requests, output = [], io.StringIO()

            def refuse(opener, request, *args, **kwargs):
                requests.append(request.full_url)
                raise ConnectionRefusedError("the test opens no connection")

            # Every urllib request passes OpenerDirector.open, so a request the preflight lets through stops here.
            with (mock.patch.dict(os.environ, env, clear=True), mock.patch.object(sys, "argv", ["music_room_audit.py"]),
                  mock.patch.object(urllib.request.OpenerDirector, "open", refuse),
                  redirect_stdout(output), redirect_stderr(output), self.assertRaises(SystemExit) as stopped):
                main()
            printed = output.getvalue() + str(stopped.exception.code)
            for value in (token, guild, "TWO Staging", KEY[:8]):
                self.assertNotIn(value, printed)
            return requests, stopped.exception.code, output.getvalue()

        for env, failure in (({"AUDIT_BOT_TOKEN": "", "AUDIT_GUILD_ID": guild}, "AUDIT_BOT_TOKEN missing"),
                             ({"AUDIT_BOT_TOKEN": token, "AUDIT_GUILD_ID": "TWO Staging"}, "AUDIT_GUILD_ID malformed"),
                             ({"AUDIT_BOT_TOKEN": f"Bot {token}", "AUDIT_GUILD_ID": guild}, "AUDIT_BOT_TOKEN malformed"),
                             ({"AUDIT_BOT_TOKEN": token, "AUDIT_GUILD_ID": guild, "AUDIT_MAPPING_KEY": KEY[:8],
                               "AUDIT_MAPPING_PATH": "unused"}, "AUDIT_MAPPING_KEY malformed")):
            with self.subTest(failure):
                requests, code, _ = run(env)
                self.assertEqual(requests, [], "a Discord request got past the preflight")
                self.assertEqual(code, f"preflight failed: {failure}")
        # Valid inputs pass the preflight and reach the refused request, so the guard above sits on the real path.
        requests, code, printed = run({"AUDIT_BOT_TOKEN": token, "AUDIT_GUILD_ID": guild})
        self.assertEqual(requests, [f"https://discord.com/api/v10/guilds/{guild}/roles"])
        self.assertEqual(code, "audit failed: ConnectionRefusedError")
        self.assertEqual(json.loads(printed.splitlines()[0]),
                         {"preflight": {"AUDIT_BOT_TOKEN": "ok", "AUDIT_GUILD_ID": "ok", "AUDIT_MAPPING_KEY": "missing"}})

    def test_output_names_no_room_role_or_member(self):
        channels = [{"id": "999", "name": "secret room", "type": 2,
                     "permission_overwrites": [overwrite("555", kind=1), overwrite(GUILD, deny=VIEW)]}]
        counts, rows = audit(GUILD, [{"id": GUILD, "permissions": EVERYONE}, {"id": "777", "permissions": "0"}], channels, KEY)
        for value in ("999", "secret room", "555", "777", GUILD):
            self.assertNotIn(value, repr(counts) + repr(rows))


if __name__ == "__main__":
    unittest.main()
