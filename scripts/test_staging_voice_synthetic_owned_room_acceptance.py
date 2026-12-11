#!/usr/bin/env python3

import contextlib
import copy
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_voice_synthetic as synth

FAKE_TOKEN = "TOK"
GUILD = synth.STAGING_GUILD_ID
CREATOR = synth.STAGING_CREATOR_ID
ME = "900"
OWN = "5001"
FOREIGN = "5002"
PRE = "5003"
REJOIN = "5004"
STRAY = "5005"
FOREIGN2 = "5006"
CAT = "4000"
OTHER_GUILD = "9999"
TEMPLATE_NAME = "\U0001f344 Synthetic’s workshop"
ORIGINAL_NAME = "Create a Lobby"
TEMP_NAME = ORIGINAL_NAME + synth.RENAME_MARKER
RESIDUE_NAME = TEMP_NAME

LIMIT_UNCERTAIN = "room user_limit write was not verified"
INITIAL_LIMIT = 0
PROBED_LIMIT = 2

def overwrites_for(member_id):
    return [{"id": GUILD, "type": 0, "allow": synth.CONNECT, "deny": 0},
            {"id": member_id, "type": 1, "allow": synth.OWNER_BITS, "deny": 0}]

def voice_update(channel_id, guild_id=GUILD, user_id=ME):
    return {"t": "VOICE_STATE_UPDATE",
            "d": {"guild_id": guild_id, "channel_id": channel_id,
                  "user_id": user_id}}

def channel_create(channel_id, guild_id=GUILD, name=TEMPLATE_NAME,
                   parent_id=CAT):
    return {"t": "CHANNEL_CREATE",
            "d": {"id": channel_id, "guild_id": guild_id, "type": 2,
                  "parent_id": parent_id, "name": name,
                  "permission_overwrites": overwrites_for(ME)}}

def room_state(channel_id, name=TEMPLATE_NAME, user_limit=INITIAL_LIMIT,
               position=17, owner=ME):
    return {"id": channel_id, "type": 2, "parent_id": CAT, "name": name,
            "position": position, "user_limit": user_limit,
            "permission_overwrites": overwrites_for(owner)}

def creator_state(name):
    return {"id": CREATOR, "type": 2, "parent_id": CAT, "name": name,
            "position": 16}

GUILD_CREATE = {"t": "GUILD_CREATE", "d": {"id": GUILD}}

def status_update(channel_id):
    return {"t": "VOICE_CHANNEL_STATUS_UPDATE",
            "d": {"id": channel_id, "status": "\U0001f4ac chatting · 1 person"}}

def channel_delete(channel_id):
    return {"t": "CHANNEL_DELETE", "d": {"id": channel_id}}

class FakeSession:
    def __init__(self, batches, me=ME):
        self._batches = [list(batch) for batch in batches]
        self.events = []
        self.me = me
        self.seq = None
        self.voices = []
        self.closed = False

    def pump(self, until, deadline):
        batch = self._batches.pop(0) if self._batches else []
        for raw in batch:
            event = {"t": raw["t"], "d": raw["d"]}
            self.events.append(event)
            if until(event):
                return event
        return None

    def voice(self, guild_id, channel_id):
        self.voices.append((guild_id, channel_id))

    def close(self):
        self.closed = True

class FakeRest:
    def __init__(self, *, rooms, guild_lists, creator_name):
        self.rooms = {cid: copy.deepcopy(state)
                      for cid, state in rooms.items()}
        self.rooms[CREATOR] = creator_state(creator_name)
        self._guild_lists = [copy.deepcopy(entry) for entry in guild_lists]
        self._guild_list_calls = 0
        self.roles = [{"id": GUILD, "name": "Staging QA",
                       "permissions": synth.VIEW | synth.MANAGE_ROLES}]
        self.member = {"roles": []}
        self.guild = {"id": GUILD, "owner_id": "1"}
        self.gets = []
        self.patches = []
        self.patch_plan = []
        self.get_plan = {}

    def rest(self, token, path, timeout=20):
        assert token == FAKE_TOKEN, "test bug: unexpected token"
        self.gets.append(path)
        plan = self.get_plan.get(path, [])
        behavior = plan.pop(0) if plan else "ok"
        if isinstance(behavior, tuple) and behavior[0] == "raise":
            raise behavior[1]
        state = self._state_for(path)
        if isinstance(behavior, tuple) and behavior[0] == "override":
            state = copy.deepcopy(state)
            state.update(behavior[1])
            return state
        return copy.deepcopy(state)

    def rest_patch(self, token, path, payload, timeout=20):
        assert token == FAKE_TOKEN, "test bug: unexpected token"
        assert path.startswith("/channels/"), f"test bug: PATCH {path}"
        cid = path.rsplit("/", 1)[1]
        self.patches.append((cid, copy.deepcopy(payload)))
        behavior = self.patch_plan.pop(0) if self.patch_plan else "ok"
        if behavior == "ok":
            self.rooms[cid].update(copy.deepcopy(payload))
            return 200, copy.deepcopy(self.rooms[cid])
        if isinstance(behavior, tuple) and behavior[0] == "status":
            return behavior[1], None
        if isinstance(behavior, tuple) and behavior[0] == "apply_then_raise":
            self.rooms[cid].update(copy.deepcopy(payload))
            raise behavior[1]
        if isinstance(behavior, tuple) and behavior[0] == "raise":
            raise behavior[1]
        raise AssertionError(f"test bug: bad patch behavior {behavior!r}")

    def _state_for(self, path):
        if path.startswith("/channels/"):
            cid = path.rsplit("/", 1)[1]
            assert cid in self.rooms, f"test bug: unscripted GET {path}"
            return self.rooms[cid]
        if path == f"/guilds/{GUILD}/channels":
            idx = min(self._guild_list_calls, len(self._guild_lists) - 1)
            self._guild_list_calls += 1
            return self._guild_lists[idx]
        if path == f"/guilds/{GUILD}/roles":
            return self.roles
        if path == f"/guilds/{GUILD}/members/{synth.STAGING_PRODUCT_BOT_ID}":
            return self.member
        if path == f"/guilds/{GUILD}":
            return self.guild
        raise AssertionError(f"test bug: unscripted GET {path}")

    def gets_to(self, channel_id):
        return sum(1 for path in self.gets
                   if path == f"/channels/{channel_id}")

def run_with_fakes(extra_argv, session, fake):
    with tempfile.TemporaryDirectory() as tmp:
        out = str(Path(tmp) / "out.json")
        argv = list(extra_argv) + ["--evidence", out]
        with mock.patch.object(synth, "Session", return_value=session), \
                mock.patch.object(synth, "rest", new=fake.rest), \
                mock.patch.object(synth, "rest_patch", new=fake.rest_patch), \
                mock.patch.object(synth, "metrics_value",
                                  new=lambda *args: None), \
                mock.patch.object(synth, "metrics_snapshot",
                                  new=lambda *args: (None, None)), \
                mock.patch.dict(os.environ,
                                {"TWO_VOICE_SYNTHETIC_BOT_TOKEN": FAKE_TOKEN},
                                clear=False):
            for var in ("TWO_STAGING_METRICS_TOKEN", "STAGING_WORKER_URL",
                        "DISCORD_STAGING_GUILD_ID"):
                os.environ.pop(var, None)
            stdout, stderr = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(stdout), \
                    contextlib.redirect_stderr(stderr):
                code = synth.main(argv)
        evidence = (json.loads(Path(out).read_text())
                    if Path(out).exists() else None)
    return code, stdout.getvalue(), stderr.getvalue(), evidence

def verdicts(evidence):
    return {c["check"]: c["verdict"] for c in evidence["checks"]}

def detail(evidence, name):
    return next(c["detail"] for c in evidence["checks"]
                if c["check"] == name)

def make_fake(*, rooms, before, after, creator_name,
              patch_plan=None, get_plan=None):
    fake = FakeRest(rooms=rooms, guild_lists=[before, after],
                    creator_name=creator_name)
    fake.patch_plan = list(patch_plan or [])
    fake.get_plan = {path: list(plan)
                     for path, plan in (get_plan or {}).items()}
    return fake

def rename_cycle():
    return [(CREATOR, {"name": TEMP_NAME}),
            (CREATOR, {"name": ORIGINAL_NAME})]

def room_round_trip():
    return [(OWN, {"user_limit": PROBED_LIMIT}),
            (OWN, {"user_limit": INITIAL_LIMIT})]

class OwnedRoomBindingTest(unittest.TestCase):

    def assert_stalled_work_io(self, waiting_on):
        batches = [[GUILD_CREATE], [channel_create(OWN), voice_update(OWN)],
                   [], [channel_create(REJOIN), voice_update(REJOIN)]]
        session, now = FakeSession(batches), [0]
        fake = make_fake(rooms={OWN: room_state(OWN)}, before=[], after=[],
                         creator_name=ORIGINAL_NAME)
        signal = synth.signal
        original = signal.getsignal(signal.SIGALRM)

        def stall():
            self.assertGreater(signal.getitimer(signal.ITIMER_REAL)[0], 0)
            now[0] = 300
            signal.setitimer(signal.ITIMER_REAL, .02)
            synth.time.sleep(2)
            self.fail("work alarm did not interrupt stalled I/O")

        pump, read = session.pump, fake.rest
        pump_wire, real_rest = synth.Session.pump, synth.rest
        session.ws = synth.WebSocket.__new__(synth.WebSocket)
        sock = session.ws.sock = mock.Mock()
        sock.recv.side_effect = lambda _n: b"\x81" if sock.recv.call_count == 1 else stall()

        def pump_until_delete(until, deadline):
            return (pump_wire(session, until, deadline) if session.voices[-1:] == [(GUILD, None)]
                    else pump(until, deadline))

        def read_until_stall(token, path):
            if path != f"/guilds/{GUILD}/channels":
                return read(token, path)
            response = mock.MagicMock()
            response.__enter__.return_value.read.side_effect = lambda _n: stall()
            with mock.patch.object(synth, "_open_no_redirect", return_value=response):
                return real_rest(token, path)

        if waiting_on == "gateway":
            session.pump = pump_until_delete
        else:
            fake.rest = read_until_stall
        with mock.patch.object(synth.time, "monotonic", side_effect=lambda: now[0]), \
                mock.patch.dict(os.environ, {"VOICE_WORK_SECONDS": "300"}):
            code, _, _, evidence = run_with_fakes(["--grace", "180"], session, fake)
        self.assertEqual((code, verdicts(evidence).get("run")), (1, "FAIL"))
        self.assertRegex(detail(evidence, "run"), r"^DeadlineExceeded:")
        self.assertEqual(fake.rooms[CREATOR]["name"], ORIGINAL_NAME)
        self.assertEqual(now[0], 300)
        self.assertTrue(session.closed)
        self.assertEqual(signal.getitimer(signal.ITIMER_REAL), (0, 0))
        self.assertIs(signal.getsignal(signal.SIGALRM), original)

class RejoinCorrelationTest(unittest.TestCase):
    def run_rejoin_case(self, rejoin_batch, *, before_extra=None,
                        delete_extra=None):
        batches = [
            [GUILD_CREATE],
            [channel_create(OWN), voice_update(OWN)],
            [status_update(OWN)],
            list(rejoin_batch),
            [channel_delete(OWN)] + list(delete_extra or []),
        ]
        rooms = {OWN: room_state(OWN)}
        if before_extra:
            rooms[before_extra["id"]] = room_state(
                before_extra["id"], owner=before_extra.get("owner", ME),
                position=before_extra.get("position", 17))
        before = [creator_state(TEMP_NAME)]
        if before_extra:
            before.append(room_state(before_extra["id"],
                                     owner=before_extra.get("owner", ME),
                                     position=before_extra.get("position", 17)))
        after = [creator_state(TEMP_NAME), room_state(OWN)]
        fake = make_fake(rooms=rooms, before=before, after=after,
                         creator_name=ORIGINAL_NAME)
        return run_with_fakes([], FakeSession(batches), fake), fake

    def assert_first_room_intact(self, evidence, fake):
        self.assertEqual(evidence["room_id"], OWN)
        found = verdicts(evidence)
        self.assertEqual(found["create"], "PASS")
        self.assertEqual(found["moved"], "PASS")
        self.assertEqual(found["limit"], "PASS")
        self.assertEqual(fake.patches,
                         [rename_cycle()[0]] + room_round_trip()
                         + [rename_cycle()[1]])

    def test_foreign_guild_rejoin_does_not_count(self):
        (code, _, _, evidence), fake = self.run_rejoin_case(
            [voice_update(FOREIGN2, guild_id=OTHER_GUILD)],
            delete_extra=[channel_delete(FOREIGN2)])
        self.assertEqual(code, 1)
        self.assertEqual(verdicts(evidence)["rejoin"], "FAIL")
        self.assert_first_room_intact(evidence, fake)

class UncertainLimitWriteTest(unittest.TestCase):
    def run_limit_case(self, *, patch_plan, get_plan=None,
                       creator_name=RESIDUE_NAME, full_run=False):
        if full_run:
            batches = [
                [GUILD_CREATE],
                [channel_create(OWN), voice_update(OWN)],
                [status_update(OWN)],
                [channel_create(REJOIN), voice_update(REJOIN)],
                [channel_delete(OWN), channel_delete(REJOIN)],
            ]
            rooms = {OWN: room_state(OWN),
                     REJOIN: room_state(REJOIN, position=18)}
            after = [creator_state(TEMP_NAME), room_state(OWN),
                     room_state(REJOIN, position=18)]
        else:
            batches = [
                [GUILD_CREATE],
                [channel_create(OWN), voice_update(OWN)],
                [], [], [],
            ]
            rooms = {OWN: room_state(OWN)}
            after = [creator_state(creator_name), room_state(OWN)]
        before = [creator_state(creator_name
                                if creator_name == RESIDUE_NAME
                                else TEMP_NAME)]
        if full_run:
            before = [creator_state(TEMP_NAME)]
        fake = make_fake(rooms=rooms, before=before, after=after,
                         creator_name=creator_name,
                         patch_plan=patch_plan, get_plan=get_plan)
        result = run_with_fakes([], FakeSession(batches), fake)
        return result, fake

    def assert_uncertain(self, evidence, detail_must_contain):
        found = verdicts(evidence)
        self.assertEqual(found["limit"], "FAIL")
        text = detail(evidence, "limit")
        self.assertIn(LIMIT_UNCERTAIN, text)
        self.assertIn(OWN, text)
        self.assertIn(str(INITIAL_LIMIT), text)
        for snippet in detail_must_contain:
            self.assertIn(snippet, text)

    def assert_bounded_cleanup(self, fake):
        self.assertEqual(fake.patches, room_round_trip())
        self.assertLessEqual(fake.gets_to(OWN), 8,
                             "cleanup must stay bounded: no retry loops")

if __name__ == "__main__":
    unittest.main()
