"""Offline checks for the replacement PRE ownership transition and readback."""

from dataclasses import replace
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, call, patch
from uuid import UUID

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
    from pre_native_takeover import TakeoverAuthority, verify_native_takeover
    from pre_ownership import CONTROL_PATH, CONTROL_REPLY_CAP, OwnershipReply
    from pre_start_stop import Deployment, EffectWindow
    from pre_target import Target, TargetError

SHAPES = ("0473/0465", "0475/0465")
EPOCH = 7
ACTOR = "fixture:pre-recovery"
VERSION = str(UUID(int=2))
FOREIGN = str(UUID(int=4))

def reply(*, active=False, header="1", fields=None, owner_fields=None):
    owner = {
        "phase": "active" if active else "fenced",
        "deploymentId": VERSION if active else None,
        "epoch": EPOCH + int(active), "oldEpoch": EPOCH + int(active) - 1,
        "oldDeploymentId": None if active else FOREIGN,
        "actor": ACTOR if active else "fixture:original-fence",
        "timestamp": "2026-11-25T00:00:00.000Z",
    }
    owner.update(owner_fields or {})
    state = {"deploymentId": VERSION, "owner": owner, "running": active}
    state.update(fields or {})
    return OwnershipReply(200, json.dumps(state).encode(), header)

class Fixture:
    def __init__(self, shape=SHAPES[0], *replies):
        target = Target("pre-fixture-test", 123, 1800000000, shape)
        self.deployment = Deployment(target, UUID(int=1), UUID(int=2), UUID(int=3))
        self.window = EffectWindow(target, target.started_at + 5)
        self.clock = Mock(return_value=target.started_at)
        self.exchange = Mock(side_effect=replies)
        self.authority = Mock(spec_set=TakeoverAuthority)
        self.authority.confirm_current.return_value = True
        self.authority.claim_once.return_value = True
        self.get = call(self.deployment, "GET", CONTROL_PATH, None)
        self.post = call(self.deployment, "POST", CONTROL_PATH, {
            "action": "takeover-exact", "expectedDeploymentId": VERSION,
            "expectedEpoch": EPOCH, "actor": ACTOR,
        })

    def verify(self, **overrides):
        args = dict(deployment=self.deployment, window=self.window, expected_epoch=EPOCH,
                    actor=ACTOR, clock=self.clock, authority=self.authority, exchange=self.exchange)
        args.update(overrides)
        return verify_native_takeover(**args)

class NativeTakeoverTests(unittest.TestCase):

    def test_unresolved_reply_cannot_trigger_a_second_takeover_even_on_reentry(self):
        # The GET still sees the old fence, so an epoch check alone would permit a second POST.
        fixture = Fixture(SHAPES[0], reply(), TimeoutError("synthetic lost reply"), reply(), reply())
        fixture.authority.claim_once.side_effect = [True, False]
        with self.assertRaisesRegex(TargetError, "^pre_native_takeover_unconfirmed$"):
            fixture.verify()
        with self.assertRaisesRegex(TargetError, "^pre_native_takeover_origin_unconfirmed$"):
            fixture.verify()
        self.assertEqual(fixture.exchange.call_args_list, [fixture.get, fixture.post, fixture.get, fixture.get])
        self.assertEqual(fixture.authority.claim_once.call_count, 2)

    def test_preflight_refuses_unpinned_or_unstopped_fence(self):
        invalid_states = (
            reply(header=None), reply(header="1, 1"), reply(fields={"deploymentId": FOREIGN}),
            reply(fields={"running": True}), reply(fields={"owner": None}),
            reply(owner_fields={"phase": "active"}), reply(owner_fields={"deploymentId": VERSION}),
            reply(owner_fields={"epoch": EPOCH - 1}), reply(owner_fields={"oldEpoch": EPOCH}),
        )
        for state in invalid_states:
            with self.subTest(state=state):
                fixture = Fixture(SHAPES[0], state)
                with self.assertRaises(TargetError):
                    fixture.verify()
                fixture.exchange.assert_called_once_with(*fixture.get.args)
                fixture.authority.claim_once.assert_not_called()

    def test_stale_origin_refuses_before_preflight_or_post(self):
        fixture = Fixture(SHAPES[0], reply())
        fixture.authority.confirm_current.side_effect = OSError("synthetic origin data")
        with self.assertRaisesRegex(TargetError, "^pre_native_takeover_origin_unconfirmed$"):
            fixture.verify()
        fixture.exchange.assert_not_called()
        fixture.authority.claim_once.assert_not_called()

        fixture.authority.confirm_current.side_effect = None
        fixture.authority.claim_once.return_value = False
        with self.assertRaisesRegex(TargetError, "^pre_native_takeover_origin_unconfirmed$"):
            fixture.verify()
        fixture.exchange.assert_called_once_with(*fixture.get.args)

    def test_invalid_inputs_refuse_before_observation(self):
        fixture = Fixture()
        target = replace(fixture.deployment.target, shape=SHAPES[1])
        invalid_inputs = (
            {"window": EffectWindow(target, fixture.window.cutoff)},
            {"deployment": replace(fixture.deployment, worker_version=UUID(int=0))},
            {"expected_epoch": True}, {"expected_epoch": 0}, {"expected_epoch": (1 << 53) - 1},
            {"actor": ""}, {"actor": "a" * 129}, {"actor": "fixture\nactor"},
        )
        for overrides in invalid_inputs:
            with self.subTest(overrides=overrides):
                with self.assertRaisesRegex(TargetError, "^pre_native_takeover_input_invalid$"):
                    fixture.verify(**overrides)
        self.assertEqual(fixture.authority.mock_calls, [])
        fixture.exchange.assert_not_called()
