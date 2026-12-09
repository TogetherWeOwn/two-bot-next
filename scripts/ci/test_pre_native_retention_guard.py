"""Focused offline checks for predecessor retention and private ingress."""

from dataclasses import FrozenInstanceError, replace
from hashlib import sha256
from pathlib import Path
import sys
import unittest
from unittest.mock import patch
from uuid import UUID

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
    from pre_native_first_create import InitialDeployment, PrivateBindingPin, PrivateBindingReadback
    from pre_native_retention_guard import RetainedVersionInventory, verify_native_pre_retention_guard
    from pre_start_stop import Deployment, EffectWindow
    from pre_target import Target, TargetError


class TupleSubclass(tuple):
    pass

class WindowSubclass(EffectWindow):
    def require_open(self, now):
        pass

class NativeRetentionGuardTests(unittest.TestCase):
    def setUp(self):
        target = Target("pre-fixture-retention", 123, 1800000000, "0473/0465")
        old, new, extra = UUID(int=1), UUID(int=2), UUID(int=3)
        destination = (target, target.worker_name, "pre-reserved")
        self.evidence = dict(
            target=target, reserved_environment=destination[2],
            window=EffectWindow(target, target.started_at + 50), now=target.started_at,
            promotion_disabled=True, predecessor=Deployment(target, UUID(int=4), old, UUID(int=5)),
            inventory=RetainedVersionInventory(*destination, old, new, (old, new, extra), True, True),
            initial=InitialDeployment(*destination, new, False, False, True, (), (), True, (old,), True),
            binding=PrivateBindingPin(*destination, UUID(int=6), new),
            serving=PrivateBindingReadback(*destination, UUID(int=6), new, True, True),
        )

    def verify(self, **overrides):
        return verify_native_pre_retention_guard(**(self.evidence | overrides))

    def test_requires_distinct_predecessor_with_complete_untouched_history(self):
        inventory = self.evidence["inventory"]
        old, new, extra = inventory.retained_versions
        cases = (
            ({"retained_versions": (new, extra)}, "predecessor_missing"),
            ({"retained_versions": ()}, "predecessor_missing"),
            ({"retained_versions": (old, extra)}, "replacement_missing"),
            ({"retained_versions": (old, new, old)}, "invalid_pre_native_retained_versions"),
            ({"inventory_complete": False}, "retention_unconfirmed"),
            ({"inventory_complete": 1}, "retention_unconfirmed"),
            ({"predecessor_untouched": False}, "retention_unconfirmed"),
            ({"predecessor_untouched": 1}, "retention_unconfirmed"),
            ({"predecessor_version": new}, "retention_unconfirmed"),
            ({"after_serving_version": old}, "retention_unconfirmed"),
            ({"after_serving_version": None}, "retention_unconfirmed"),
            ({"after_serving_version": str(new)}, "retention_unconfirmed"),
            ({"retained_versions": (old, str(new))}, "invalid_pre_native_retained_versions"),
            ({"retained_versions": (str(old),)}, "invalid_pre_native_retained_versions"),
            ({"retained_versions": [old, new, extra]}, "invalid_pre_native_retained_versions"),
        )
        for changes, error in cases:
            with self.subTest(changes=changes), self.assertRaisesRegex(TargetError, error):
                self.verify(inventory=replace(inventory, **changes))
        with self.assertRaisesRegex(TargetError, "invalid_pre_native_replacement_version"):
            self.verify(initial=replace(self.evidence["initial"], version=old))

    def test_refuses_public_or_unconfirmed_ingress(self):
        initial = self.evidence["initial"]
        cases = (
            ("workers_dev", True), ("workers_dev", 0), ("preview_urls", True), ("preview_urls", 0),
            ("routes", ("example.invalid/*",)), ("routes", []), ("routes", TupleSubclass()),
            ("custom_domains", ("example.invalid",)), ("custom_domains", []),
            ("complete", False), ("complete", 1), ("closed_from_first_effect", False),
            ("closed_from_first_effect", 1),
        )
        for field, value in cases:
            with self.subTest(field=field, value=value), self.assertRaisesRegex(TargetError, "ingress_unconfirmed"):
                self.verify(initial=replace(initial, **{field: value}))
