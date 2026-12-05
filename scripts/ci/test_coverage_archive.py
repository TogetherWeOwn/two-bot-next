"""Exercise the archive bridge with an executable libtest-shaped fixture."""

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
        cov = self.root / "cov"
        cov.write_text(
            "#!/usr/bin/env python3\nimport os, shlex, subprocess\n"
            "runner = shlex.split(os.environ['CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER'])\n"
            f"env = os.environ | {{'CARGO_PKG_NAME': 'package', 'LLVM_PROFILE_FILE': {str(self.root / 'profile')!r}}}\n"
            f"subprocess.run(runner + [{str(harness)!r}], cwd={str(self.root / 'package')!r}, env=env, check=True)\n"
            + "".join(f"print({json.dumps({'reason': 'compiler-artifact', 'executable': str(path), 'profile': {'test': test}, 'filenames': []})!r})\n"
                      for path, test in ((harness, True), (helper, False)))
        )
        cov.chmod(0o755)
        self.invoke("pack", str(cov), str(self.path)).check_returncode()

    def test_same_run_archive_replays_original_filters_and_failure(self):
        self.commands.unlink()
        self.restore().check_returncode()
        self.assertEqual((self.target / "debug/helper").stat().st_mode & 0o7777, 0o755)
        self.assertTrue((self.target / "debug/build/package/hash/fingerprint").is_dir())
        for args, status in (([], 0), (["--ignored", "--test-threads=1"], 1)):
            result = self.invoke("replay", "llvm-cov", *archive.BUILD_ARGS, "--", *args, "--skip", "b",
                                 TWO_COV_PARTITION="0/2", TWO_COV_INVENTORY=str(self.root / "inventory"))
            self.assertEqual(result.returncode, status, result.stderr)

    def test_rejects_digest_run_tree_and_unsafe_members(self):
        for expected, args in (
                ("digest differs", {"digest": "0" * 64}),
                ("same run, event tree", {"GITHUB_RUN_ID": "43"}),
                ("checkout differs from the event SHA", {"GITHUB_SHA": "0" * 40})):
            result = self.restore(**args)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(expected, result.stderr)
            shutil.rmtree(self.target, ignore_errors=True)
        with tarfile.open(self.path, "w:gz") as tar:
            tar.addfile(tarfile.TarInfo("../outside"))
        result = self.restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("invalid coverage archive member", result.stderr)
        self.assertFalse((self.target.parent / "outside").exists())
