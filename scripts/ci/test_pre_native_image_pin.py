"""Synthetic exact-scope checks for the dormant native image pin verifier."""

from dataclasses import FrozenInstanceError, replace
from pathlib import Path
import sys
import unittest
from unittest.mock import ANY, Mock, call, patch
from uuid import UUID

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
    from pre_native_image_pin import (
        ImageIdentity, ImageMapReadback, LoopbackFixtures, NativeImageAdmission, NativeImagePinResult,
        NativeInspect, NativeScope, NativeStart, verify_native_image_pin,
    )
    from pre_start_stop import Deployment, EffectWindow
    from pre_target import Target, TargetError

BEGIN = 1800000000
MANIFEST = "sha256:" + "a" * 64
CONFIG = "sha256:" + "b" * 64
FOREIGN = "sha256:" + "c" * 64
REPOSITORY = "registry.example.invalid/pre/replacement"
REFERENCE = f"{REPOSITORY}@{MANIFEST}"
ALIAS = "pre-replacement"
INSTANCE = "fixture-instance"
SUBCLASS_SCOPE = type("ScopeText", (str,), {})("pre-fixture-test")

class Fixture:
    def __init__(self, *, ipv6=False):
        shape = "0475/0465" if ipv6 else "0473/0465"
        target = Target("pre-fixture-test", 123, BEGIN, shape)
        deployment = Deployment(target, UUID(int=1), UUID(int=2), UUID(int=3))
        self.scope = NativeScope(deployment, "a" * 32, "pre-test", "b" * 32, "c" * 64)
        self.image = ImageIdentity(REFERENCE, MANIFEST, CONFIG, "linux/amd64")
        host = "::1" if ipv6 else "127.0.0.1"
        authority = f"[{host}]" if ipv6 else host
        self.fixtures = LoopbackFixtures(f"ws://{authority}:8081", f"http://{authority}/", host, 5432,
                                         postgres_disposable=True, postgres_http_intercept=False,
                                         in_container=True, enable_internet=False)
        self.admission = NativeImageAdmission(self.scope, EffectWindow(target, BEGIN + 10),
                                              ALIAS, self.image, self.fixtures)
        self.receipt = NativeStart(self.scope, INSTANCE, BEGIN + 2)
        self.observed = NativeInspect(self.scope, INSTANCE, True, MANIFEST, True)
        self.adapter = Mock()
        self.adapter.clock.side_effect = [BEGIN, BEGIN + 1, BEGIN + 3, BEGIN + 4]
        self.adapter.read_images.return_value = ImageMapReadback(self.scope, {ALIAS: REFERENCE})
        self.adapter.resolve_image.return_value = self.image
        self.adapter.start.return_value = self.receipt
        self.adapter.inspect.return_value = self.observed

    def verify(self):
        return verify_native_image_pin(enabled=True, admission=self.admission,
                                       read_images=self.adapter.read_images, resolve_image=self.adapter.resolve_image,
                                       clock=self.adapter.clock, start=self.adapter.start, inspect=self.adapter.inspect)

class NativeImagePinTests(unittest.TestCase):

    def test_refuses_mutable_or_unexpected_image_map_before_resolution(self):
        for images in ({}, {"unexpected": REFERENCE}, {ALIAS: REFERENCE, "extra": REFERENCE},
                       {ALIAS: REPOSITORY}, {ALIAS: f"{REPOSITORY}:latest"},
                       {ALIAS: f"{REPOSITORY}@{FOREIGN}"}):
            with self.subTest(images=images):
                f = Fixture()
                f.adapter.read_images.return_value = ImageMapReadback(f.scope, images)
                with self.assertRaisesRegex(TargetError, "map_unconfirmed$"):
                    f.verify()
                f.adapter.resolve_image.assert_not_called()
                f.adapter.start.assert_not_called()

    def test_refuses_manifest_config_platform_or_reference_mismatch(self):
        for change in (dict(manifest_digest=FOREIGN, reference=f"{REPOSITORY}@{FOREIGN}"),
                       dict(config_digest=FOREIGN), dict(platform="linux/arm64"),
                       dict(reference=f"other.example.invalid/pre/replacement@{MANIFEST}")):
            with self.subTest(change=change):
                f = Fixture()
                f.adapter.resolve_image.return_value = replace(f.image, **change)
                with self.assertRaisesRegex(TargetError, "resolution_unconfirmed$"):
                    f.verify()
                f.adapter.start.assert_not_called()

    def test_refuses_internet_or_nonlocal_fixture_configuration(self):
        for change in (dict(enable_internet=True), dict(enable_internet=0), dict(in_container=False),
                       dict(discord_gateway_url="ws://example.invalid:8081"),
                       dict(discord_gateway_url="ws://127.0.0.1:65536"),
                       dict(discord_api_base="http://127.0.0.1@example.invalid"),
                       dict(discord_api_base="http://[::ffff:127.0.0.1]"),
                       dict(postgres_host="db.example.invalid"), dict(postgres_host="::"),
                       dict(postgres_disposable=False), dict(postgres_http_intercept=True)):
            with self.subTest(change=change):
                f = Fixture()
                f.admission = replace(f.admission, fixtures=replace(f.fixtures, **change))
                with self.assertRaises(TargetError):
                    f.verify()
                self.assertEqual(f.adapter.mock_calls, [])

    def test_lost_start_does_not_retry_or_expose_adapter_error(self):
        f = Fixture()
        f.adapter.start.side_effect = OSError("synthetic private payload")
        with self.assertRaisesRegex(TargetError, "^pre_native_image_start_unconfirmed$") as error:
            f.verify()
        self.assertIsNone(error.exception.__context__)
        f.adapter.start.assert_called_once()
        f.adapter.inspect.assert_not_called()
