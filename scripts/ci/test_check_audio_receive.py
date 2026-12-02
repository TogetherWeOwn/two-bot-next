"""Exercise the CI guard against disposable Cargo workspaces and ELF binaries."""

import json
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
CRATES_IO = 'source = "registry+https://github.com/rust-lang/crates.io-index"\n'


class AudioReceiveGuardTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.source = self.root / "crates/fixture/src/lib.rs"
        self.source.parent.mkdir(parents=True)
        self.source.write_text("use twilight_model::gateway::payload::incoming::VoiceStateUpdate;\n")
        (self.root / "Cargo.toml").write_text('[workspace]\nresolver = "2"\nmembers = ["crates/fixture"]\n')
        (self.source.parents[1] / "Cargo.toml").write_text(
            '[package]\nname = "fixture"\nversion = "0.1.0"\nedition = "2021"\n'
        )
        self.write_lock("fixture", "twilight-model")

    def write_lock(self, *names):
        packages = [f'[[package]]\nname = "{name}"\nversion = "0.1.0"\n' for name in names]
        (self.root / "Cargo.lock").write_text("version = 4\n\n" + "\n".join(packages))

    def run_guard(self, *args):
        return subprocess.run(
            [sys.executable, str(GUARD), "--root", str(self.root), *args],
            capture_output=True, text=True, timeout=30,
        )

    def test_outbound_voice_state_passes(self):
        target = self.root / "build"
        result = self.run_guard("--build-music-worker", str(target))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("workspace package is absent", result.stdout)
        self.assertFalse(target.exists())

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

    def music_workspace(self):
        (self.root / "Cargo.toml").write_text(
            '[workspace]\nresolver = "2"\nmembers = ["crates/*"]\n'
            '[workspace.dependencies]\nopusic-sys = "=0.7.9"\n'
        )
        worker = self.root / "crates/music-worker"
        audio = self.root / "crates/music-audio"
        for directory in (worker, audio):
            (directory / "src").mkdir(parents=True)
        (worker / "Cargo.toml").write_text(
            '[package]\nname = "music-worker"\nversion = "0.1.0"\nedition = "2021"\n'
            '[dependencies]\ndavey = "=0.1.2"\ntwo-bot-music-audio = { path = "../music-audio" }\n'
        )
        (worker / "src/main.rs").write_text("use davey::DaveSession;\nfn main() {}\n")
        (audio / "Cargo.toml").write_text(
            '[package]\nname = "two-bot-music-audio"\nversion = "0.1.0"\nedition = "2021"\n'
            '[dependencies]\nopusic-sys.workspace = true\n'
            'binding = { package = "opusic-c", version = "=1.6.1" }\n'
        )
        (audio / "src/lib.rs").write_text("use opusic_c::Encoder;\n")
        self.write_music_lock()
        return worker, audio

    def write_music_lock(self, *, opusic_sys="0.7.9", fixture_deps=(), opus_source=CRATES_IO):
        packages = (
            ("fixture", "0.1.0", "", fixture_deps),
            ("music-worker", "0.1.0", "", ["davey", "two-bot-music-audio"]),
            ("two-bot-music-audio", "0.1.0", "", ["opusic-c", "opusic-sys"]),
            ("davey", "0.1.2", CRATES_IO, []),
            ("opusic-c", "1.6.1", CRATES_IO, ["opusic-sys"]),
            ("opusic-sys", opusic_sys, opus_source, []),
        )
        (self.root / "Cargo.lock").write_text("version = 4\n\n" + "\n".join(
            f'[[package]]\nname = "{name}"\nversion = "{version}"\n{source}'
            f'dependencies = {json.dumps(list(dependencies))}\n'
            for name, version, source, dependencies in packages
        ))

    def compile_elf(self, source, *flags):
        fixture = self.root / "fixture.c"
        binary = self.root / "music-worker"
        fixture.write_text(source)
        subprocess.run(["cc", str(fixture), "-o", str(binary), *flags], check=True, timeout=15)
        return str(binary)

    def test_pinned_send_only_worker_passes(self):
        self.music_workspace()
        binary = self.compile_elf("int opus_encode(void) { return 0; } int main(void) { return opus_encode(); }")
        result = self.run_guard("--music-worker-binary", binary)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Music worker ELF passed", result.stdout)

    def test_worker_requires_binary(self):
        self.music_workspace()
        result = self.run_guard()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("must have a checked release artifact", result.stderr)

    def test_artifact_requires_worker_package(self):
        binary = self.compile_elf("int main(void) { return 0; }")
        result = self.run_guard("--music-worker-binary", binary)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("artifact requires the music-worker workspace package", result.stderr)

    def test_worker_cannot_skip_by_leaving_workspace(self):
        self.music_workspace()
        manifest = self.root / "Cargo.toml"
        manifest.write_text(manifest.read_text().replace('"crates/*"', '"crates/fixture", "crates/music-audio"'))
        result = self.run_guard()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("music-worker must be a workspace member", result.stderr)

    def test_lock_rejects_other_versions_and_sources(self):
        self.music_workspace()
        for changes in ({"opusic_sys": "0.7.10"}, {"opus_source": ""}):
            with self.subTest(changes=changes):
                self.write_music_lock(**changes)
                result = self.run_guard()
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("Cargo.lock: disallowed package 'opusic-sys'", result.stderr)

    def test_manifest_rejects_non_exact_requirements(self):
        self.music_workspace()
        workspace = self.root / "Cargo.toml"
        workspace.write_text(workspace.read_text().replace('"=0.7.9"', '"0.7.9"'))
        result = self.run_guard()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("crates/music-audio/Cargo.toml: opusic-sys requires", result.stderr)

    def test_exact_pin_rejects_other_direct_consumers(self):
        self.music_workspace()
        manifest = self.source.parents[1] / "Cargo.toml"
        with manifest.open("a") as file:
            file.write('[target.\'cfg(windows)\'.dev-dependencies]\n'
                       'renamed = { package = "davey", version = "=0.1.2" }\n')
        result = self.run_guard()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("crates/fixture/Cargo.toml: davey requires", result.stderr)

    def test_lock_rejects_transitive_use_by_main_bot(self):
        self.music_workspace()
        self.write_music_lock(fixture_deps=["two-bot-music-audio 0.1.0"])
        result = self.run_guard()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("Cargo.lock: 'fixture' may not depend on 'two-bot-music-audio'", result.stderr)

    def test_music_crates_reject_receive_source(self):
        worker, _ = self.music_workspace()
        source = worker / "src/main.rs"
        for receive in ("use opusic_c::{Config, Decoder};", "session.decrypt(1, kind, packet);",
                        "DaveAlias::decrypt(&mut session, 1, kind, packet);",
                        "use opusic_sys::opus_decode24;", "use songbird::events::VoiceTick;"):
            with self.subTest(receive=receive):
                source.write_text(receive)
                result = self.run_guard()
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("crates/music-worker/src/main.rs:1: disallowed audio-receive marker", result.stderr)

    def test_main_bot_rejects_music_crate_imports(self):
        self.music_workspace()
        for receive in ("use davey::DaveSession;", "use opusic_c::Encoder;"):
            with self.subTest(receive=receive):
                self.source.write_text(receive)
                result = self.run_guard()
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("crates/fixture/src/lib.rs:1: disallowed audio-receive marker", result.stderr)

    def test_binary_with_decoder_symbols_fails(self):
        self.music_workspace()
        names = ("opus_decode24", "opus_decoder_create", "opus_multistream_decode_float",
                 "opus_dred_decoder_init", "opus_projection_decode", "opus_custom_decode",
                 "celt_decode_with_ec", "celt_decoder_init", "silk_Decode")
        # Keep the decoder symbols local so a dynsym-only scan misses them.
        binary = self.compile_elf("\n".join(f"static int {name}(void) {{ return 1; }}" for name in names)
                                  + "\nint main(void) { return " + " + ".join(f"{name}()" for name in names) + "; }")
        result = self.run_guard("--music-worker-binary", binary)
        self.assertEqual(result.returncode, 1, result.stdout)
        for name in names:
            self.assertIn(f"music-worker ELF: disallowed symbol {name}", result.stderr)

    def test_binary_with_rust_v0_dave_decrypt_symbol_fails(self):
        self.music_workspace()
        # A v0 inherent method symbol, including the crate disambiguator.
        binary = self.compile_elf(
            'int decrypt(void) __asm__("_RNvMNtCs0_5davey7sessionNtNtCs0_5davey7session11DaveSession7decrypt");\n'
            'int decrypt(void) { return 1; } int main(void) { return decrypt(); }'
        )
        result = self.run_guard("--music-worker-binary", binary)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("DaveSession>::decrypt", result.stderr)

    def test_synthetic_dave_peer_requires_compiler_gated_test_module(self):
        worker, _ = self.music_workspace()
        binary = self.compile_elf("int main(void) { return 0; }")
        test_module = worker / "src/tests.rs"
        decrypt = "synthetic_peer.decrypt(1, kind, packet);\n"
        cfg = "#![cfg(test)]\n"
        test_module.write_text(cfg + decrypt)
        result = self.run_guard("--music-worker-binary", binary)
        self.assertEqual(result.returncode, 0, result.stderr)
        test_module.write_text(decrypt)
        result = self.run_guard("--music-worker-binary", binary)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("crates/music-worker/src/tests.rs:1:", result.stderr)
        test_module.write_text(cfg + "use opusic_c::Decoder;\n")
        result = self.run_guard("--music-worker-binary", binary)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("crates/music-worker/src/tests.rs:2:", result.stderr)

    def test_binary_with_dynamic_opus_or_runtime_loader_fails(self):
        self.music_workspace()
        library = self.root / "libopus.so.0"
        subprocess.run(["cc", "-x", "c", "-shared", "-fPIC", "-Wl,-soname,libopus.so.0",
                        "-o", str(library), "-"], input="int opus_encode(void) { return 0; }",
                       text=True, check=True, timeout=15)
        binary = self.compile_elf("int main(void) { return 0; }", "-Wl,--no-as-needed", str(library))
        result = self.run_guard("--music-worker-binary", binary)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("disallowed dynamic library 'libopus.so.0'", result.stderr)
        binary = self.compile_elf("#include <dlfcn.h>\nint main(int argc, char **argv) {\n"
                                  "return argc != 2 || dlopen(argv[1], RTLD_NOW) == 0; }", "-ldl")
        result = self.run_guard("--music-worker-binary", binary)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("disallowed symbol dlopen", result.stderr)

    def test_stripped_binary_fails(self):
        self.music_workspace()
        binary = self.compile_elf("int main(void) { return 0; }", "-s")
        result = self.run_guard("--music-worker-binary", binary)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("must retain its full symbol table", result.stderr)
