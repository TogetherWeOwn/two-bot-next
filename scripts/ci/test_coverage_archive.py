"""Exercise the archive bridge with an executable libtest-shaped fixture."""

import hashlib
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
args = sys.argv[1:]
chosen = ["a", "b", "c"] if "--ignored" not in args else ["c"]
chosen = [name for name in chosen if name != "b"]
if "--exact" in args:
    chosen = [name for name in chosen if name in args[args.index("--exact")+1:]]
if "--list" in args:
    for name in chosen:
        print(f"{name}: test")
    print(f"{len(chosen)} tests, 0 benchmarks")
else:
    pathlib.Path(args[-1]).write_text("".join(f"ok {name}\\n" for name in chosen if name != "c"))
    pathlib.Path(os.environ["LLVM_PROFILE_FILE"]).write_text(",".join(chosen))
"""


class CoverageArchiveTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.target = self.root / archive.TARGET
        self.path = self.root / "build.tar.gz"
        self.pkg = self.root / "package"
        self.pkg.mkdir()
        self.git("init", "-q")
        self.git("-c", "user.name=CI", "-c", "user.email=ci@example.invalid",
                 "commit", "-qm", "fixture", "--allow-empty")
        self.env = os.environ | {"GITHUB_SHA": self.git("rev-parse", "HEAD").strip(),
                                 "GITHUB_RUN_ID": "42", "GITHUB_OUTPUT": str(self.root / "output")}

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, text=True)

    def invoke(self, *args, **env):
        return subprocess.run([sys.executable, archive.__file__, *args], cwd=self.root,
                              env=self.env | env, capture_output=True, text=True)

    def pack_fixture(self, missing=False):
        unit = self.target / "debug/build/package/hash"
        harness = unit / "out/harness"
        helper = self.target / "debug/helper"
        harness.parent.mkdir(parents=True)
        (unit / "fingerprint").mkdir()
        for binary in (harness, helper):
            binary.write_text(HARNESS)
            binary.chmod(0o755)
        cov = self.root / "cov"
        cov.write_text(
            "#!/usr/bin/env python3\nimport os, shlex, subprocess\n"
            "runner = shlex.split(os.environ['CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER'])\n"
            f"env = os.environ | {{'CARGO_PKG_NAME': 'package', 'LLVM_PROFILE_FILE': {str(self.root / 'profile')!r}}}\n"
            f"subprocess.run(runner + [{str(harness)!r}], cwd={str(self.pkg)!r}, env=env, check=True)\n"
            + "".join(f"print({json.dumps({'reason': 'compiler-artifact', 'executable': str(path), 'profile': {'test': test}, 'filenames': []})!r})\n"
                      for path, test in ((harness, not missing), (helper, False)))
        )
        cov.chmod(0o755)
        return self.invoke("pack", str(cov), str(self.path))

    def test_same_run_archive_replays_original_filters_and_failure(self):
        process = self.pack_fixture()
        self.assertEqual(process.returncode, 0, process.stderr)
        shutil.rmtree(self.target)
        digest = hashlib.sha256(self.path.read_bytes()).hexdigest()
        restored = self.invoke("unpack", str(self.path), digest)
        self.assertEqual(restored.returncode, 0, restored.stderr)
        self.assertTrue((self.target / "debug/build/package/hash/fingerprint").is_dir())
        for part, args, expected_status, expected_profile in (
                ("0/2", ["--skip", "b"], 0, "a"),
                ("0/2", ["--ignored", "--test-threads=1", "--skip", "b"], 1, "c")):
            with self.subTest(args=args):
                result = self.invoke("replay", "llvm-cov", *archive.BUILD_ARGS, "--", *args,
                                     TWO_COV_PARTITION=part, TWO_COV_INVENTORY=str(self.root / "inventory"))
                self.assertEqual(result.returncode, expected_status, result.stderr)
                self.assertEqual((self.root / "profile").read_text(), expected_profile)

    def test_rejects_digest_run_tree_and_unsafe_members(self):
        self.assertEqual(self.pack_fixture().returncode, 0)
        digest = hashlib.sha256(self.path.read_bytes()).hexdigest()
        shutil.rmtree(self.target)
        result = self.invoke("unpack", str(self.path), "0" * 64)
        self.assertIn("digest differs", result.stderr)
        self.assertFalse(self.target.exists())
        result = self.invoke("unpack", str(self.path), digest, GITHUB_RUN_ID="43")
        self.assertIn("same run, event tree", result.stderr)
        shutil.rmtree(self.target)
        result = self.invoke("unpack", str(self.path), digest, GITHUB_SHA="0" * 40)
        self.assertIn("checkout differs from the event SHA", result.stderr)
        shutil.rmtree(self.target)
        with tarfile.open(self.path, "w:gz") as tar:
            tar.addfile(tarfile.TarInfo("../outside"))
        result = self.invoke("unpack", str(self.path), hashlib.sha256(self.path.read_bytes()).hexdigest())
        self.assertIn("invalid coverage archive member", result.stderr)

    def test_rejects_mismatched_cargo_inventory(self):
        result = self.pack_fixture(missing=True)
        self.assertIn("disagree with its compiled test inventory", result.stderr)
        self.assertFalse(self.path.exists())
