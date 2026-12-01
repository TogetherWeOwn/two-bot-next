"""Exercise the CI guard against disposable lockfiles and Rust source trees."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

GUARD = Path(__file__).with_name("check_audio_receive.py").resolve()
POLICY_MESSAGE = (
    "Blocked: TWO Privacy Policy v12 promises TWO Bot never listens to, records or "
    "stores voice/audio in voice channels. Adding audio-receive code needs a Privacy "
    "& Legal review first."
)


class AudioReceiveGuardTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.source = self.root / "crates/fixture/src/lib.rs"
        self.source.parent.mkdir(parents=True)
        self.source.write_text("use twilight_model::gateway::payload::incoming::VoiceStateUpdate;\n")
        self.write_lock("fixture", "twilight-model")

    def write_lock(self, *names):
        packages = [f'[[package]]\nname = "{name}"\nversion = "0.1.0"\n' for name in names]
        (self.root / "Cargo.lock").write_text("version = 4\n\n" + "\n".join(packages))

    def run_guard(self):
        return subprocess.run(
            [sys.executable, str(GUARD), "--root", str(self.root)],
            capture_output=True, text=True, timeout=5,
        )

    def test_outbound_voice_state_passes(self):
        result = self.run_guard()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_disallowed_packages_fail(self):
        names = (
            "songbird", "audiopus", "audiopus_sys", "opus", "magnum-opus", "opus-rs",
            "libopus_sys", "mousiki", "dave", "davey", "libdave-sys", "discord-rust-voice",
        )
        self.write_lock("fixture", *names)
        result = self.run_guard()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn(POLICY_MESSAGE, result.stderr)
        for name in names:
            self.assertIn(f"Cargo.lock: disallowed package {name!r}", result.stderr)

    def test_receive_apis_fail_at_source_line(self):
        for marker in (
            "VoiceTick", "EventContext::VoicePacket", "CoreEvent::RtpPacket",
            "CoreEvent::RtcpPacket", "songbird::events::context_data::VoiceData",
            "receive\n::Handler", "opus::{ Decoder }",
        ):
            with self.subTest(marker=marker):
                self.source.write_text(f"\nuse {marker};\n")
                result = self.run_guard()
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(POLICY_MESSAGE, result.stderr)
                self.assertIn("crates/fixture/src/lib.rs:2:", result.stderr)

    def test_workspace_root_source_is_checked(self):
        locations = ("src/lib.rs", "tests/audio.rs", "examples/audio.rs", "benches/audio.rs", "build.rs")
        for location in locations:
            with self.subTest(location=location):
                path = self.root / location
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("use CoreEvent::RtpPacket;\n")
                result = self.run_guard()
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(POLICY_MESSAGE, result.stderr)
                self.assertIn(f"{location}:1:", result.stderr)
                path.unlink()

    def test_empty_package_inventory_fails(self):
        (self.root / "Cargo.lock").write_text("version = 4\npackage = []\n")
        result = self.run_guard()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("expected packages in Cargo.lock", result.stderr)
