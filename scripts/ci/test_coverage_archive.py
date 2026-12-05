"""Exercise the archive bridge with an executable libtest-shaped fixture."""

import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

import coverage_archive as archive

HARNESS = """#!/usr/bin/env python3
import os, pathlib, sys
assert pathlib.Path.cwd().name == os.environ["CARGO_PKG_NAME"] == "package"
assert pathlib.Path("../target/llvm-cov-target/debug/helper").is_file()
assert pathlib.Path("../docs/generated/commands.md").read_text() == "reference fixture"
args = sys.argv
assert args[args.index("--skip") + 1] == "b"
name = "c" if "--ignored" in args else "a"
if "--list" in args:
    print(f"{name}: test\\n1 tests, 0 benchmarks")
else:
    assert os.environ["LLVM_PROFILE_FILE"].endswith("/profile")
    assert args[args.index("--exact") + 1] == name
    pathlib.Path(args[-1]).write_text("ok a\\n" if name == "a" else "")
"""


class CoverageArchiveTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.target = self.root / archive.TARGET
        self.path = self.root / "build.tar.gz"
        (self.root / "package").mkdir()
        self.commands = self.root / archive.COMMANDS
        self.commands.parent.mkdir(parents=True)
        self.commands.write_text("reference fixture")
        self.git("init", "-q")
        self.git("-c", "user.name=CI", "-c", "user.email=ci@example.invalid",
                 "commit", "-qm", "fixture", "--allow-empty")
        self.env = os.environ | {"GITHUB_SHA": self.git("rev-parse", "HEAD").strip(),
                                 "GITHUB_RUN_ID": "42", "GITHUB_OUTPUT": str(self.root / "output")}
        self.pack_fixture()
        shutil.rmtree(self.target)

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, text=True)

    def invoke(self, *args, **env):
        return subprocess.run([sys.executable, archive.__file__, *args], cwd=self.root,
                              env=self.env | env, capture_output=True, text=True)

    def restore(self, digest=None, **env):
        return self.invoke("unpack", str(self.path), digest or archive.checksum(self.path), **env)

    def pack_fixture(self):
        unit = self.target / "debug/build/package/hash"
        harness = unit / "out/harness"
        helper = self.target / "debug/helper"
        harness.parent.mkdir(parents=True)
        (unit / "fingerprint").mkdir()
        for binary in (harness, helper):
            binary.write_text(HARNESS)
            binary.chmod(0o6755)
        self.pack_with(reported=((harness, True), (helper, False)), run=(harness,)).check_returncode()

    def pack_with(self, reported, run, **env):
        """Pack through a fake cargo-llvm-cov that runs `run` and reports `reported` artifacts."""
        cov = self.root / "cov"
        cov.write_text(
            "#!/usr/bin/env python3\nimport os, shlex, subprocess\n"
            "open(os.environ['COVERAGE_INVOCATIONS'], 'a').close()\n"
            "runner = shlex.split(os.environ['CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER'])\n"
            f"env = os.environ | {{'CARGO_PKG_NAME': 'package', 'LLVM_PROFILE_FILE': {str(self.root / 'profile')!r}}}\n"
            + "".join(f"subprocess.run(runner + [{str(path)!r}], cwd={str(self.root / 'package')!r}, env=env, check=True)\n"
                      for path in run)
            + "".join(f"print({json.dumps({'reason': 'compiler-artifact', 'executable': str(path), 'profile': {'test': test}, 'filenames': []})!r})\n"
                      for path, test in reported)
        )
        cov.chmod(0o755)
        return self.invoke("pack", str(cov), str(self.path), **env)

    def test_same_run_archive_replays_original_filters_and_failure(self):
        self.commands.unlink()
        self.restore().check_returncode()
        self.assertEqual((self.target / "debug/helper").stat().st_mode & 0o7777, 0o755)
        self.assertTrue((self.target / "debug/build/package/hash/fingerprint").is_dir())
        for args, status in (([], 0), (["--ignored", "--test-threads=1"], 1)):
            result = self.invoke("replay", "llvm-cov", *archive.BUILD_ARGS, "--", *args, "--skip", "b",
                                 TWO_COV_PARTITION="0/2", TWO_COV_INVENTORY=str(self.root / "inventory"))
            self.assertEqual(result.returncode, status, result.stderr)

    def assertRefused(self, result, message):
        """A refusal is a nonzero exit with its diagnostic and without the success report."""
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(message, result.stderr)
        self.assertNotIn("restored coverage archive", result.stdout)

    def write_members(self, *members):
        with tarfile.open(self.path, "w:gz") as tar:
            for name, data, kind in members:
                entry = tarfile.TarInfo(name)
                entry.type = kind
                entry.size = len(data) if kind == tarfile.REGTYPE else 0
                if kind == tarfile.SYMTYPE:
                    entry.linkname = "../escaped"
                tar.addfile(entry, io.BytesIO(data) if kind == tarfile.REGTYPE else None)

    def test_rejects_digest_run_and_tree(self):
        for expected, args in (
                ("digest differs", {"digest": "0" * 64}),
                ("same run, event tree", {"GITHUB_RUN_ID": "43"}),
                ("checkout differs from the event SHA", {"GITHUB_SHA": "0" * 40})):
            with self.subTest(expected):
                self.addCleanup(shutil.rmtree, self.target, ignore_errors=True)
                self.assertRefused(self.restore(**args), expected)
                shutil.rmtree(self.target, ignore_errors=True)

    def test_refused_member_leaves_destinations_outside_the_archive_root_untouched(self):
        outside = self.target.parent / "outside"
        absolute = self.root / "absolute-outside"
        cases = (
            # Only the traversal check can refuse this one: it is a regular file under debug/.
            ("traversal", "debug/../../outside", tarfile.REGTYPE, outside),
            # The debug/ prefix check also refuses an absolute name; this pins the outcome.
            ("absolute", str(absolute), tarfile.REGTYPE, absolute),
            ("outside the debug tree", "elsewhere/file", tarfile.REGTYPE, self.target / "elsewhere/file"),
            ("link", "debug/link", tarfile.SYMTYPE, self.target / "debug/link"),
        )
        for label, name, kind, destination in cases:
            with self.subTest(label):
                self.addCleanup(shutil.rmtree, self.target, ignore_errors=True)
                self.write_members((name, b"payload", kind))
                self.assertRefused(self.restore(), "invalid coverage archive member")
                self.assertFalse(destination.exists() or destination.is_symlink(), destination)
                shutil.rmtree(self.target, ignore_errors=True)
        with self.subTest("existing outside file"):
            outside.write_text("sentinel")
            self.write_members(("debug/../../outside", b"payload", tarfile.REGTYPE))
            self.assertRefused(self.restore(), "invalid coverage archive member")
            self.assertEqual(outside.read_text(), "sentinel")

    def test_incomplete_harness_inventory_packs_neither_archive_nor_digest(self):
        harness = self.target / "debug/build/package/hash/out/harness"
        second = harness.with_name("second")
        helper = self.target / "debug/helper"
        for binary in (harness, second, helper):
            binary.parent.mkdir(parents=True, exist_ok=True)
            binary.write_text(HARNESS)
            binary.chmod(0o755)
        disagree = "Cargo test invocations disagree with its compiled test inventory"
        cases = (
            ("compiled harness never ran", ((harness, True), (second, True)), (harness,), disagree),
            ("ran harness was not compiled", ((harness, True),), (harness, second), disagree),
            ("harness ran twice", ((harness, True),), (harness, harness), disagree),
            # An empty recorded plan with no compiled harness agrees with Cargo; only `not tests` refuses it.
            ("no harness recorded or compiled", ((helper, False),), (), disagree),
            ("no harness ran", ((harness, True),), (), disagree),
        )
        for label, reported, run, message in cases:
            with self.subTest(label):
                self.path.unlink(missing_ok=True)
                output = self.root / "pack-output"
                output.unlink(missing_ok=True)
                result = self.pack_with(reported, run, GITHUB_OUTPUT=str(output))
                self.assertRefused(result, message)
                self.assertFalse(self.path.exists(), "an incomplete inventory produced an archive")
                self.assertNotIn("sha256", output.read_text() if output.exists() else "")
                self.assertNotIn("coverage archive", result.stdout)
