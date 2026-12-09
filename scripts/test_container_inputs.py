"""Offline fixtures for the container-smoke selector; no Docker or GitHub needed.

Mirrors the `scripts/test_container_smoke.py` pattern: pure decision logic
tested hermetically. The workflow-yaml surface (selector job wiring, step
gating, push-always-build) is asserted by parsing check.yml as text, the
same stdlib-only technique as `scripts/test-secret-scan.py`. Diff fixtures
run the real git binary on a throwaway repo and skip without it.
"""

import importlib.util
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location(
    "container_inputs", Path(__file__).with_name("container-inputs.py"))
inputs = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(inputs)

ROOT = Path(__file__).resolve().parents[1]
CHECK_YML = ROOT / ".github/workflows/check.yml"
FUZZ_TARGET = "fuzz/fuzz_targets/custom_command_template.rs"
FUZZ_SEED = "fuzz/corpus/custom_command_template/seed-fixture"

def local_package_id(crate):
    with (ROOT / "crates" / crate / "Cargo.toml").open("rb") as manifest:
        package = tomllib.load(manifest)["package"]
    return package["name"], package["version"], None

def reachable_locked_packages(packages, root):
    graph = {}
    by_name = {}
    for package in packages:
        name = package["name"]
        identity = (name, package["version"], package.get("source"))
        if identity in graph:
            raise ValueError(f"duplicate Cargo.lock package {identity!r}")
        graph[identity] = package.get("dependencies", [])
        by_name.setdefault(name, []).append(identity)

    def resolve(dependency):
        match = re.fullmatch(r"(\S+)(?: (\S+)(?: \((.+)\))?)?", dependency)
        if match is None:
            raise ValueError(f"invalid Cargo.lock dependency {dependency!r}")
        name, version, source = match.groups()
        candidates = [pkg for pkg in by_name.get(name, ())
                      if version is None or pkg[1] == version]
        if version is None and len({pkg[1] for pkg in candidates}) != 1:
            raise ValueError(f"expected one version for Cargo.lock dependency {dependency!r}")
        if source is None:
            # Cargo omits the source for path packages, even when a remote
            # package with the same name and version exists.
            candidates = [pkg for pkg in candidates if pkg[2] is None] or candidates
        elif source.startswith("git+"):
            # Cargo omits the precise commit from Git dependency references.
            candidates = [pkg for pkg in candidates
                          if pkg[2] and pkg[2].partition("#")[0] == source]
        else:
            candidates = [pkg for pkg in candidates if pkg[2] == source]
        if len(candidates) != 1:
            raise ValueError(f"expected one package for Cargo.lock dependency {dependency!r}")
        return candidates[0]

    pending = [root]
    reachable = set()
    while pending:
        package = pending.pop()
        if package not in reachable:
            reachable.add(package)
            pending.extend(resolve(dep) for dep in graph[package])
    return reachable

class SelectionTests(unittest.TestCase):

    def test_locked_dependencies_distinguish_versions_and_sources(self):
        registry = "registry+https://example.invalid/index"
        git = "git+https://example.invalid/bridge?branch=main"
        bot = {"name": "bot", "version": "1.0.0"}
        packages = [
            bot,
            {"name": "player", "version": "1.0.0"},
            {"name": "bridge", "version": "1.0.0", "source": registry},
            {"name": "bridge", "version": "2.0.0"},
            {"name": "bridge", "version": "2.0.0", "source": f"{git}#abcdef",
             "dependencies": ["player"]},
        ]
        for dependency, reaches_player in [
            ("bridge 1.0.0", False),
            ("bridge 2.0.0", False),
            (f"bridge 2.0.0 ({git})", True),
        ]:
            with self.subTest(dependency=dependency):
                bot["dependencies"] = [dependency]
                reachable = reachable_locked_packages(packages, ("bot", "1.0.0", None))
                self.assertEqual(("player", "1.0.0", None) in reachable, reaches_player)

        for dependency in ["bridge", "bridge 3.0.0", f"bridge 2.0.0 ({registry})"]:
            with self.subTest(dependency=dependency):
                bot["dependencies"] = [dependency]
                with self.assertRaisesRegex(ValueError, "Cargo.lock dependency"):
                    reachable_locked_packages(packages, ("bot", "1.0.0", None))

    def test_unrecognized_paths_fail_closed(self):
        for path in ["brand-new-dir/thing.txt", "Dockerfile.new",
                     "scripts", "crates", "wrangler", ".gitattributes",
                     ".github/UNKNOWN"]:
            with self.subTest(path=path):
                self.assertTrue(inputs.is_image_input(path), path)

@unittest.skipUnless(shutil.which("git"), "git binary required")
class ChangedFilesTests(unittest.TestCase):
    """`changed_files` against a throwaway repo; needs only the git binary."""

    @staticmethod
    def git(root, *args):
        subprocess.run(
            ["git", "-C", str(root), "-c", "commit.gpgsign=false", *args],
            check=True, capture_output=True)

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.git(self.root, "init", "-q")
        self.git(self.root, "config", "user.email", "ci@example.invalid")
        self.git(self.root, "config", "user.name", "ci")
        self.git(self.root, "config", "diff.renames", "true")

    def commit_files(self, files):
        for path, content in files.items():
            target = self.root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content)
        self.git(self.root, "add", "-A")
        self.git(self.root, "commit", "-q", "-m", "fixture")

    def test_rename_into_docs_lists_both_paths(self):
        # With rename detection, `git mv src/lib.rs docs/lib.md` lists only the
        # destination, the diff looks docs-only and the image build is skipped.
        self.commit_files({"src/lib.rs": "pub fn one() -> u32 { 1 }\n"})
        (self.root / "docs").mkdir()
        self.git(self.root, "mv", "src/lib.rs", "docs/lib.md")
        self.commit_files({})
        changed = inputs.changed_files("HEAD~1", "HEAD", root=self.root)
        self.assertCountEqual(changed, ["src/lib.rs", "docs/lib.md"])
        self.assertTrue(inputs.needs_image_build(changed))

    def set_up_fuzz_comparison(self):
        self.commit_files({
            ".dockerignore": (ROOT / ".dockerignore").read_text(),
            "scripts/container-inputs.py": (ROOT / "scripts/container-inputs.py").read_text(),
            FUZZ_TARGET: "// base\n",
            FUZZ_SEED: "a seed\n",
        })

    def select_build(self, base="HEAD~1", head="HEAD"):
        result = subprocess.run(
            [sys.executable, str(self.root / "scripts/container-inputs.py"),
             "--base-ref", base, "--head-ref", head],
            check=True, capture_output=True, text=True, timeout=30,
        )
        return result.stdout.strip()

class WorkflowSurfaceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = CHECK_YML.read_text()
        cls.on_block = cls.text.split("\njobs:")[0]
        cls.selector = cls.text.split("  container-inputs:")[1].split("\n  container:")[0]
        cls.container = cls.text.split("\n  container:")[1].split("\n  fuzz-compile:")[0]

if __name__ == "__main__":
    unittest.main()
