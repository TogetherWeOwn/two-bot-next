"""Verify native PRE registry closure with synthetic, offline evidence."""

from dataclasses import FrozenInstanceError, replace
from hashlib import sha256
from pathlib import Path
import sys
import unittest
from unittest.mock import patch
from uuid import UUID

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
    from pre_admission import AdmissionRecord, SettlementSource
    from pre_native_registry_verifier import NativeRegistryReadback, verify_native_pre_registry_closure
    from pre_registry_cleanup import RegistryDisposition, RegistryReservation
    from pre_start_stop import Deployment, EffectWindow
    from pre_target import Target, TargetError

TARGET = Target("pre-fixture-test", 123, 1_800_000_000, "0473/0465")
WINDOW = EffectWindow(TARGET, TARGET.started_at + 600)
DEPLOYMENT = Deployment(TARGET, UUID(int=1), UUID(int=2), UUID(int=3))
RECORD = AdmissionRecord(TARGET, DEPLOYMENT.start_id, True, SettlementSource.PROVIDER)
REPOSITORY = "registry.example.invalid/staging/two-bot-next-attendance-predecessor-staging"
REFERENCE = f"{REPOSITORY}@sha256:{'a' * 64}"
RESERVATION = RegistryReservation(TARGET, REFERENCE)
NOW = TARGET.started_at + 20
READBACK = NativeRegistryReadback(TARGET, REFERENCE, RegistryDisposition.ALREADY_ABSENT, True, NOW - 1)

def verify(deployment=DEPLOYMENT, **overrides):
    inputs = dict(window=WINDOW, record=RECORD, reservation=RESERVATION, readback=READBACK,
                  promotion_disabled=True, now=NOW)
    inputs.update(overrides)
    return verify_native_pre_registry_closure(deployment, **inputs)

class NativeRegistryClosureTests(unittest.TestCase):

    def test_refuses_without_explicit_promotion_hold(self):
        for value in (False, None, 1, "true"):
            with self.subTest(value=value), self.assertRaises(TargetError):
                verify(promotion_disabled=value)

    def test_requires_full_target_even_when_provider_names_match(self):
        other_target = replace(TARGET, shape="0475/0465")
        self.assertEqual(other_target.provider_names, TARGET.provider_names)
        for field, value in (
            ("deployment", replace(DEPLOYMENT, target=other_target)),
            ("window", replace(WINDOW, target=other_target)),
            ("record", replace(RECORD, target=other_target)),
            ("reservation", replace(RESERVATION, target=other_target)),
            ("readback", replace(READBACK, target=other_target)),
        ):
            with self.subTest(field=field), self.assertRaises(TargetError):
                verify(**{field: value})

    def test_requires_affirmative_complete_absence(self):
        for changes in (
            {"inventory_complete": False}, {"inventory_complete": 1},
            {"disposition": RegistryDisposition.UNRESOLVED_DIGEST_REFERENCE},
            {"disposition": RegistryDisposition.ALREADY_ABSENT.value},
        ):
            with self.subTest(changes=changes), self.assertRaises(TargetError):
                verify(readback=replace(READBACK, **changes))
