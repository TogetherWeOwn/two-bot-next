"""Exercise the CI guard against disposable Cargo workspaces and ELF binaries."""

import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from check_audio_receive import check_lock, load_toml

GUARD = Path(__file__).with_name("check_audio_receive.py").resolve()
FIXTURE = Path(__file__).with_name("fixtures") / "audio_receive"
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

    def assert_blocked(self, reason, *args):
        result = self.run_guard(*args)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn(reason, result.stderr)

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
        self.music_workspace()
        for marker in (
            "VoiceTick", "EventContext::VoicePacket", "CoreEvent::RtpPacket",
            "CoreEvent::RtcpPacket", "songbird::events::context_data::VoiceData",
            "receive\n::Handler", "opus::{ Decoder }", "davey::DaveSession", "opusic_c::Encoder",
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
        shutil.copytree(FIXTURE, self.root, dirs_exist_ok=True)
        return self.root / "crates/music-worker"

    def compile_elf(self, source, *flags):
        binary = self.root / "music-worker"
        subprocess.run(["cc", str(FIXTURE / source), "-o", str(binary), *flags], check=True, timeout=15)
        return str(binary)

    def test_pinned_send_only_worker_passes(self):
        self.music_workspace()
        result = self.run_guard("--music-worker-binary", self.compile_elf("encoder.c"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Music worker ELF check passed", result.stdout)

    def test_worker_requires_binary(self):
        self.assert_blocked("artifact requires the music-worker workspace package",
                            "--music-worker-binary", self.compile_elf("encoder.c"))
        self.music_workspace()
        self.assert_blocked("must have a checked release artifact")
        manifest = self.root / "Cargo.toml"
        manifest.write_text(manifest.read_text().replace('"crates/*"', '"crates/fixture", "crates/music-audio"'))
        self.assert_blocked("music-worker must be a workspace member")

    def test_lock_rejects_other_versions_and_sources(self):
        self.music_workspace()
        lock = self.root / "Cargo.lock"
        original = lock.read_text()
        wrong_version = original.replace('"0.7.9"', '"0.7.10"')
        path_source = original.rsplit("source = ", 1)[0]
        for contents in (wrong_version, path_source):
            lock.write_text(contents)
            self.assert_blocked("Cargo.lock: disallowed package 'opusic-sys'")

    def test_manifest_rejects_non_exact_requirements(self):
        self.music_workspace()
        workspace = self.root / "Cargo.toml"
        workspace.write_text(workspace.read_text().replace('"=0.7.9"', '"0.7.9"'))
        self.assert_blocked("crates/music-audio/Cargo.toml: opusic-sys requires")

    def test_exact_pin_rejects_other_direct_consumers(self):
        self.music_workspace()
        manifest = self.source.parents[1] / "Cargo.toml"
        with manifest.open("a") as file:
            file.write('[target.\'cfg(windows)\'.dev-dependencies]\n'
                       'renamed = { package = "opusic-sys", version = "=0.7.9" }\n')
        self.assert_blocked("crates/fixture/Cargo.toml: opusic-sys requires")

    def test_lock_rejects_transitive_use_by_main_bot(self):
        self.music_workspace()
        lock = self.root / "Cargo.lock"
        lock.write_text(lock.read_text().replace('dependencies = []', 'dependencies = ["two-bot-music-audio 0.1.0"]'))
        self.assert_blocked("Cargo.lock: 'fixture' may not depend on 'two-bot-music-audio'")

    def test_native_binding_lock_is_limited_to_the_worker(self):
        deny = re.compile("|".join(load_toml(GUARD.with_name("audio-receive-denylist.toml"))["packages"]))
        approved = dict.fromkeys(("music-worker-dave", "music-worker", "two-bot-music-audio"), "0.1.0")
        binding = {"name": "music-worker-dave", "version": "0.1.0"}
        worker = {"name": "music-worker", "version": "0.1.0", "dependencies": [binding["name"]]}
        self.assertEqual(check_lock([binding, worker], deny, approved), [])
        for replacement in ({"version": "0.2.0"}, {"source": "registry+https://github.com/rust-lang/crates.io-index"}):
            with self.subTest(replacement=replacement):
                self.assertIn("Cargo.lock: disallowed package 'music-worker-dave'",
                              check_lock([{**binding, **replacement}], deny, approved))
        self.assertIn("Cargo.lock: 'two-bot-music-audio' may not depend on 'music-worker-dave'",
                      check_lock([binding, {**worker, "name": "two-bot-music-audio"}], deny, approved))

    def test_music_library_runs_source_and_dependency_checks_without_elf(self):
        source = self.music_workspace() / "src/main.rs"
        source.rename(source.with_name("lib.rs"))
        result = self.run_guard("--build-music-worker", str(self.root / "build"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("no worker binary", result.stdout)

    def test_music_crates_reject_receive_source(self):
        source = self.music_workspace() / "src/main.rs"
        for receive in ("use opusic_c::{Config, Decoder};", "session.decrypt(1, kind, packet);",
                        "DaveAlias::decrypt(&mut session, 1, kind, packet);",
                        "use opusic_sys::opus_decode24;", "use songbird::events::VoiceTick;"):
            with self.subTest(receive=receive):
                source.write_text(receive)
                self.assert_blocked("crates/music-worker/src/main.rs:1: disallowed audio-receive marker")

    def test_binary_with_decoder_symbols_fails(self):
        self.music_workspace()
        names = ("opus_decode24", "opus_decoder_create", "opus_multistream_decode_float",
                 "opus_dred_decoder_init", "opus_projection_decode", "opus_custom_decode",
                 "celt_decode_with_ec", "celt_decoder_init", "silk_Decode")
        result = self.run_guard("--music-worker-binary", self.compile_elf("decoder.c"))
        self.assertEqual(result.returncode, 1, result.stdout)
        for name in names:
            self.assertIn(f"music-worker ELF: disallowed symbol {name}", result.stderr)

    def test_binary_with_rust_v0_dave_decrypt_symbol_fails(self):
        self.music_workspace()
        self.assert_blocked("DaveSession>::decrypt", "--music-worker-binary", self.compile_elf("dave_decrypt.c"))

    def test_synthetic_dave_peer_requires_compiler_gated_test_module(self):
        test_module = self.music_workspace() / "src/tests.rs"
        artifact = ("--music-worker-binary", self.compile_elf("encoder.c"))
        decrypt = "synthetic_peer.decrypt(1, kind, packet);\n"
        cfg = "#![cfg(test)]\n"
        test_module.write_text(cfg + decrypt)
        result = self.run_guard(*artifact)
        self.assertEqual(result.returncode, 0, result.stderr)
        test_module.write_text(decrypt)
        self.assert_blocked("crates/music-worker/src/tests.rs:1:", *artifact)
        test_module.write_text(cfg + "use opusic_c::Decoder;\n")
        self.assert_blocked("crates/music-worker/src/tests.rs:2:", *artifact)

    def test_binary_with_dynamic_opus_or_unpinned_loader_fails(self):
        self.music_workspace()
        library = self.root / "libopus.so.0"
        subprocess.run(["cc", str(FIXTURE / "encoder.c"), "-shared", "-fPIC", "-Wl,-soname,libopus.so.0",
                        "-o", str(library)], check=True, timeout=15)
        binary = self.compile_elf("encoder.c", "-Wl,--no-as-needed", str(library))
        self.assert_blocked("disallowed dynamic library 'libopus.so.0'", "--music-worker-binary", binary)
        for flags in ((), ('-DEXTRA="/run/music/worker.sock"',)):
            with self.subTest(flags=flags):
                result = self.run_guard("--music-worker-binary", self.compile_elf("pinned_loader.c", "-ldl", *flags))
                self.assertEqual(result.returncode, 0, result.stderr)
        loader = "runtime loader may name only /opt/dave/lib/libdave.so"
        self.assert_blocked(loader, "--music-worker-binary", self.compile_elf("runtime_loader.c", "-ldl"))
        argv = self.compile_elf("pinned_and_argv_loader.c", "-ldl")
        self.assert_blocked("expected one runtime loader call site, found 2", "--music-worker-binary", argv)
        extra = self.compile_elf("pinned_loader.c", "-ldl", '-DEXTRA="libopus.so.0"')
        self.assert_blocked(loader + ", found ['libopus.so.0']", "--music-worker-binary", extra)
        (self.music_workspace() / "src/load.rs").write_text("use libloading::Library;\n")
        self.assert_blocked("crates/music-worker/src/load.rs:1:", "--music-worker-binary", extra)

    def test_loader_source_is_confined_to_one_pinned_load(self):
        self.music_workspace()
        artifact = ("--music-worker-binary", self.compile_elf("encoder.c"))
        # Sources outside the fixture workspace's members are still scanned.
        workspace = self.root / "Cargo.toml"
        workspace.write_text(workspace.read_text().replace(
            "[workspace]\n", '[workspace]\nexclude = ["crates/music-worker-dave", "crates/music-core"]\n'))
        dave = self.root / "crates/music-worker-dave/src"
        dave.mkdir(parents=True)
        pinned = ('const LIBDAVE: &str = "/opt/dave/lib/libdave.so";\n'
                  "fn load(p: &Path) { Library::new(p); }\nfn new() { Api::load(Path::new(LIBDAVE)); }\n")
        gate = '#[cfg(all(feature = "fixture", debug_assertions))]\nmod fixture;\n'
        (dave / "lib.rs").write_text(pinned + gate)
        (dave / "fixture.rs").write_text("fn load(path: &Path) { Api::load(path); }\n")
        result = self.run_guard(*artifact)
        self.assertEqual(result.returncode, 0, result.stderr)
        for accepted in ("#[cfg(debug_assertions)]\nmod fixture;\n",
                         '#[cfg(all(any(test, feature = "fixture"), debug_assertions))]\nmod fixture;\n'):
            with self.subTest(accepted=accepted):
                (dave / "lib.rs").write_text(pinned + accepted)
                result = self.run_guard(*artifact)
                self.assertEqual(result.returncode, 0, result.stderr)
        counts = "music-worker-dave: expected one library constructor and one pinned load"
        for source, reason in (
                (pinned + "fn other(p: &Path) { Api::load(p); }\n", "crates/music-worker-dave/src/lib.rs:3:"),
                (pinned + "fn again(p: &Path) { Library::new(p); }\n" + gate, counts + ", found 2 and 1"),
                (pinned + gate + "fn twice() { Api::load(Path::new(LIBDAVE)); }\n", counts + ", found 1 and 2"),
                (pinned.replace("/opt/dave/lib", "/tmp") + gate, "LIBDAVE must be /opt/dave/lib/libdave.so"),
                (pinned + "mod fixture;\n", "crates/music-worker-dave/src/fixture.rs:1:"),
                (pinned + '#[cfg(any(debug_assertions, feature = "fixture"))]\nmod fixture;\n',
                 "crates/music-worker-dave/src/fixture.rs:1:"),
                (pinned + '#[cfg(not(debug_assertions))]\nmod fixture;\n',
                 "crates/music-worker-dave/src/fixture.rs:1:")):
            with self.subTest(source=source):
                (dave / "lib.rs").write_text(source)
                self.assert_blocked(reason, *artifact)
        (dave / "lib.rs").write_text(pinned + gate)
        core = self.root / "crates/music-core/src/lib.rs"
        core.parent.mkdir(parents=True)
        core.write_text("fn load(p: &Path) { Library::new(p); }\n")
        self.assert_blocked("crates/music-core/src/lib.rs:1:", *artifact)

    def test_loader_or_decryptor_names_fail_in_any_crate(self):
        self.music_workspace()
        artifact = ("--music-worker-binary", self.compile_elf("encoder.c"))
        for source in ("fn load(p: &Path) { Library::new(p); }\n", "extern \"C\" { fn dlopen(); }\n",
                       "const NAME: &[u8] = b\"daveDecryptorDecrypt\";\n"):
            with self.subTest(source=source):
                self.source.write_text(source)
                self.assert_blocked("crates/fixture/src/lib.rs:1:", *artifact)
        self.source.write_text("fn main() {}\n")
        decryptor = self.compile_elf("pinned_loader.c", "-ldl", '-DEXTRA="daveDecryptorDecrypt"')
        self.assert_blocked("names the libdave decryptor daveDecryptorDecrypt", "--music-worker-binary", decryptor)
        # The name is checked in a binary without a runtime loader as well.
        named = self.compile_elf("encoder.c", '-DNAME="daveDecryptorDecrypt"')
        self.assert_blocked("names the libdave decryptor daveDecryptorDecrypt", "--music-worker-binary", named)

    def test_only_the_bindings_may_depend_on_the_loader_crate(self):
        deny = re.compile("|".join(load_toml(GUARD.with_name("audio-receive-denylist.toml"))["packages"]))
        binding = {"name": "music-worker-dave", "version": "0.1.0", "dependencies": ["libloading"]}
        approved = {"music-worker-dave": "0.1.0"}
        self.assertEqual(check_lock([binding], deny, approved), [])
        other = {"name": "fixture", "version": "0.1.0", "dependencies": ["libloading 0.8.9"]}
        self.assertIn("Cargo.lock: 'fixture' may not depend on 'libloading'", check_lock([binding, other], deny, approved))

    def test_binary_with_search_paths_or_another_interpreter_fails(self):
        self.music_workspace()
        runpath = self.compile_elf("encoder.c", "-Wl,-rpath,/tmp/music", "-Wl,--enable-new-dtags")
        self.assert_blocked("disallowed dynamic tag RUNPATH", "--music-worker-binary", runpath)
        interpreter = self.compile_elf("encoder.c", "-Wl,--dynamic-linker=/tmp/ld.so")
        self.assert_blocked("unexpected program interpreter", "--music-worker-binary", interpreter)
        audit = self.compile_elf("encoder.c", "-Wl,--audit=libaudit.so")
        self.assert_blocked("disallowed dynamic tag AUDIT", "--music-worker-binary", audit)

    def test_stripped_binary_fails(self):
        self.music_workspace()
        self.assert_blocked("must retain its full symbol table", "--music-worker-binary", self.compile_elf("encoder.c", "-s"))
