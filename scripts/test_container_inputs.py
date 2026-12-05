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
    def test_image_sources_always_build(self):
        build = [
            "Dockerfile", ".dockerignore", "Cargo.toml", "Cargo.lock",
            "fuzz/Cargo.toml", "fuzz/Cargo.lock",
            "rust-toolchain.toml", "deny.toml", "migrations.lock",
            "wrangler/wrangler.toml",
            "crates/core/src/lib.rs", "crates/bot/src/main.rs",
            "crates/store/src/migrations.rs", "crates/cutover/build.rs",
            "src/lib.rs",
            "crates/store/migrations/0400_initial.sql",
            "crates/cutover/migrations/0001_funnel.sql",
            "crates/store/sql/web_v1.sql",
            "sql/database_role_matrix.sql",
            "sql/database_roles.sql",
            "sql/verify_database_roles.sql",
            "crates/core/tests/feeds.rs",
            "crates/cutover/tests/settings_db.rs",
            "crates/core/tests/fixtures/legacy_registry.json",
            "crates/store/build.rs",
            ".github/workflows/check.yml",
            ".github/workflows/nightly.yml",
            ".github/workflows/release.yml",
            ".github/workflows/deploy-staging.yml",
            ".github/workflows/secret-scan.yml",
            ".github/workflows/pr-lint.yml",
            "scripts/container-smoke.py",
            "scripts/container-inputs.py",
            "scripts/check-docker-manifests.py",
            "scripts/test-docker-deps.py",
            "scripts/test_check_docker_manifests.py",
            "scripts/test_container_smoke.py",
            "scripts/test-logging-container.py",
            "scripts/test_container_inputs.py",
        ]
        for path in build:
            with self.subTest(path=path):
                self.assertTrue(inputs.is_image_input(path), path)
                self.assertTrue(inputs.needs_image_build([path]), path)

    def test_non_image_changes_skip(self):
        skip = [
            "docs/voice-rooms.md", "docs/runbook.md", "docs/metrics.md",
            "deploy/two-bot-next-backup.service",
            "tests/voice_templates/validate.py",
            "tests/voice_templates/naming_golden.json",
            "wrangler/src/index.ts", "wrangler/src/alert-rules.ts",
            "wrangler/test/alert-rules.test.ts",
            "wrangler/test/container.test.ts",
            ".github/pull_request_template.md",
            ".github/CODEOWNERS", ".github/dependabot.yml",
            "LICENSE", "CHANGELOG.md", ".editorconfig", ".gitignore",
            ".gitleaks.toml", ".gitleaksignore",
            "release-please-config.json", ".release-please-manifest.json",
            "README.md", "AGENTS.md", "CONTEXT.md",
            "scripts/release-pr-state.cjs",
            "scripts/test-release-retry.py",
            "scripts/test-secret-scan.py",
            "scripts/check-migrations.py",
        ]
        for path in skip:
            with self.subTest(path=path):
                self.assertFalse(inputs.is_image_input(path), path)
        self.assertFalse(inputs.needs_image_build(skip))

    def test_mixed_diff_builds(self):
        self.assertTrue(inputs.needs_image_build(
            ["docs/runbook.md", "crates/core/src/lib.rs"]))

    def test_only_known_player_rust_sources_skip(self):
        skip = [
            "crates/music-audio/src/lib.rs",
            "crates/music-nntune/src/lib.rs",
            "crates/music-worker/src/lib.rs",
            "crates/music-worker-dave/src/lib.rs",
        ]
        self.assertFalse(inputs.needs_image_build(skip))
        for path in [
            "crates/music-core/src/lib.rs",
            "crates/music-unknown/src/lib.rs",
            "crates/music-worker/Cargo.toml",
            "crates/music-worker/Dockerfile",
            "crates/music-worker/build.rs",
            "crates/music-worker/native-components.json",
            "crates/music-worker/src/unknown.bin",
            " crates/music-worker/src/lib.rs",
        ]:
            with self.subTest(path=path):
                self.assertTrue(inputs.needs_image_build([*skip, path]))

    def test_player_source_exceptions_are_outside_bot_dependency_graph(self):
        # Cargo.lock includes dev and target-specific edges, so this is a
        # conservative superset of the Dockerfile's release build graph.
        with (ROOT / "Cargo.lock").open("rb") as lockfile:
            packages = tomllib.load(lockfile)["package"]
        reachable = reachable_locked_packages(packages, local_package_id("bot"))
        self.assertIn(local_package_id("music-core"), reachable)
        locked_local = {(pkg["name"], pkg["version"], None) for pkg in packages
                        if "source" not in pkg}
        for crate in inputs.PLAYER_SOURCE_CRATES:
            with self.subTest(crate=crate):
                player = local_package_id(crate)
                self.assertIn(player, locked_local)
                self.assertNotIn(player, reachable, f"remove {crate} from the source exceptions")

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

    def test_root_docker_context_excludes_fuzz_targets_and_corpus(self):
        root_ignore = ROOT / ".dockerignore"
        _, rules, following = root_ignore.read_bytes().rpartition(b"\nfuzz/fuzz_targets\nfuzz/corpus\n")
        self.assertTrue(rules)
        self.assertEqual([line for line in following.splitlines() if line.strip().startswith(b"!")],
                         [b"!crates/core/tests/reference_docs.rs"])
        self.assertFalse((ROOT / "Dockerfile.dockerignore").exists())
        self.assertFalse((ROOT / "Dockerfile.dockerignore").is_symlink())
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
        self.assertIn("fuzz", workspace["exclude"])
        self.assertNotIn("fuzz", workspace["members"])
        self.assertFalse(any(source.startswith("fuzz/")
                             for source in inputs.dockerfile_dependency_sources()))

    def test_only_canonical_fuzz_targets_and_seed_paths_qualify(self):
        for path in (FUZZ_TARGET, FUZZ_SEED, "fuzz/corpus/another_target/subdir/seed.bin"):
            with self.subTest(path=path):
                self.assertTrue(inputs.is_fuzz_source_or_seed(path))
        for path in (
            "fuzz/Cargo.toml", "fuzz/Cargo.lock", "fuzz/build.rs", "fuzz/src/main.rs",
            "fuzz/fuzz_targets/build.toml", "fuzz/fuzz_targets-old/target.rs",
            "fuzz/corpus/seed-at-corpus-root", "fuzz/corpus-backup/target/seed-one",
            f"./{FUZZ_TARGET}", f" {FUZZ_TARGET}", f"{FUZZ_SEED}\ncopy",
            f"{FUZZ_SEED}é", "fuzz/corpus/../other/seed-one",
        ):
            with self.subTest(path=path):
                self.assertFalse(inputs.is_fuzz_source_or_seed(path))

    def test_empty_diff_skips(self):
        self.assertFalse(inputs.needs_image_build([]))

    def test_unrecognized_paths_fail_closed(self):
        for path in ["brand-new-dir/thing.txt", "Dockerfile.new",
                     "scripts", "crates", "wrangler", ".gitattributes",
                     ".github/UNKNOWN"]:
            with self.subTest(path=path):
                self.assertTrue(inputs.is_image_input(path), path)

    def test_new_root_markdown_skips(self):
        # Markdown is never compiled into the image; a brand-new root doc
        # is safe to skip (unlike a brand-new root *directory*, which
        # builds via the fail-closed default).
        self.assertFalse(inputs.is_image_input("PACKAGES.md"))

    def test_root_rs_files_are_checked_not_skipped(self):
        # A Rust file at the repo root is outside crates//src/; the
        # fail-closed default owns it. This test pins the current
        # classification, not a claim that such files exist.
        self.assertTrue(inputs.is_image_input("odd-root-file.rs"))

    def test_every_dockerfile_dependency_source_is_an_image_input(self):
        sources = inputs.dockerfile_dependency_sources()
        self.assertTrue(sources, "expected COPY sources before COPY . .")
        self.assertIn("Cargo.toml", sources)
        self.assertIn("Cargo.lock", sources)
        self.assertIn("crates/core/Cargo.toml", sources)
        for source in sources:
            with self.subTest(source=source):
                self.assertTrue(inputs.is_image_input(source), source)

    def test_dockerfile_dependency_sources_match_manifest_checker(self):
        # Same region the manifest checker replays: everything before the
        # real-sources COPY. If the Dockerfile grows a second COPY layer,
        # both parsers must move together.
        docker = (ROOT / "Dockerfile").read_text()
        self.assertEqual(docker.count("COPY . ."), 1)
        layer, _rest = docker.split("COPY . .", 1)
        line_sources = [source
                        for line in layer.replace("\\\n", " ").splitlines()
                        if line.startswith("COPY ")
                        for source in __import__("shlex").split(line)[1:-1]]
        self.assertEqual(inputs.dockerfile_dependency_sources(), line_sources)

    def test_cli_prints_true_on_image_change(self):
        with patch.object(inputs, "changed_files",
                          return_value=["crates/core/src/lib.rs"]):
            with patch("builtins.print") as printed:
                self.assertEqual(
                    inputs.main(["--base-ref", "a", "--head-ref", "b"]), 0)
                printed.assert_called_once_with("true")

    def test_cli_prints_false_on_docs_only(self):
        with patch.object(inputs, "changed_files",
                          return_value=["docs/runbook.md"]):
            with patch("builtins.print") as printed:
                self.assertEqual(
                    inputs.main(["--base-ref", "a", "--head-ref", "b"]), 0)
                printed.assert_called_once_with("false")

    def test_cli_fails_closed_when_diff_is_undecidable(self):
        import subprocess
        with patch.object(inputs, "changed_files",
                          side_effect=subprocess.CalledProcessError(128, "git")):
            with patch("builtins.print"):
                self.assertEqual(
                    inputs.main(["--base-ref", "a", "--head-ref", "b"]), 2)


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

    def test_player_only_skips_but_player_and_lockfile_build(self):
        player = "crates/music-worker/src/lib.rs"
        self.commit_files({player: "// base\n", "Cargo.lock": "# base\n"})
        self.commit_files({player: "// updated\n"})
        changed = inputs.changed_files("HEAD~1", "HEAD", root=self.root)
        self.assertEqual(changed, [player])
        self.assertFalse(inputs.needs_image_build(changed))
        self.commit_files({"Cargo.lock": "# updated\n"})
        mixed = inputs.changed_files("HEAD~2", "HEAD", root=self.root)
        self.assertCountEqual(mixed, [player, "Cargo.lock"])
        self.assertTrue(inputs.needs_image_build(mixed))

    def test_rename_from_shared_crate_into_player_still_builds(self):
        shared = "crates/music-core/src/shared.rs"
        player = "crates/music-worker/src/shared.rs"
        self.commit_files({shared: "pub struct Shared;\n"})
        (self.root / player).parent.mkdir(parents=True)
        self.git(self.root, "mv", shared, player)
        self.commit_files({})
        changed = inputs.changed_files("HEAD~1", "HEAD", root=self.root)
        self.assertCountEqual(changed, [shared, player])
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

    def test_fuzz_target_corpus_and_combined_diffs_skip_image_build(self):
        self.set_up_fuzz_comparison()
        self.commit_files({FUZZ_TARGET: "// revise the target\n"})
        self.assertEqual(self.select_build(), "false")
        self.commit_files({FUZZ_SEED: "a different seed\n"})
        self.assertEqual(self.select_build(), "false")
        self.assertEqual(self.select_build(base="HEAD~2"), "false")
        (self.root / FUZZ_SEED).unlink()
        self.commit_files({})
        self.assertEqual(self.select_build(), "false")

    def test_fuzz_inputs_mixed_with_other_paths_select_image_build(self):
        self.set_up_fuzz_comparison()
        for other in ("fuzz/Cargo.toml", "fuzz/Cargo.lock", "fuzz/README.md",
                      "fuzz/build.rs", "src/lib.rs", "docs/guide.md",
                      "crates/music-worker/src/lib.rs", "unclassified.file"):
            with self.subTest(other=other):
                self.commit_files({FUZZ_TARGET: f"// changed with {other}\n", other: "mixed\n"})
                self.assertEqual(self.select_build(), "true")

    def test_fuzz_diff_confirms_the_tested_merge_tree(self):
        self.set_up_fuzz_comparison()
        self.commit_files({FUZZ_TARGET: "// revise the target\n"})
        self.commit_files({"src/lib.rs": "// present only on the tested checkout\n"})
        self.assertEqual(self.select_build(base="HEAD~2", head="HEAD~1"), "true")

    def test_fuzz_context_override_or_reinclusion_selects_build(self):
        self.set_up_fuzz_comparison()
        self.commit_files({FUZZ_TARGET: "// revise the target\n"})
        ignore = self.root / ".dockerignore"
        for negation in (f"!{FUZZ_TARGET}", "!**/*.rs"):
            with self.subTest(negation=negation):
                with ignore.open("a") as rules:
                    rules.write(f"{negation}\n")
                self.assertEqual(self.select_build(), "true")
                self.git(self.root, "restore", "--", ".dockerignore")
        (self.root / "Dockerfile.dockerignore").write_text(".git\n")
        self.assertEqual(self.select_build(), "true")
        ignore.unlink()
        (self.root / "Dockerfile.dockerignore").unlink()
        self.assertEqual(self.select_build(), "true")

    def test_ambiguous_fuzz_changes_select_build(self):
        self.set_up_fuzz_comparison()
        path = self.root / FUZZ_TARGET
        path.chmod(0o755)
        self.commit_files({})
        self.assertEqual(self.select_build(), "true")
        path.unlink()
        path.symlink_to("other.rs")
        self.commit_files({})
        self.assertEqual(self.select_build(), "true")
        self.commit_files({f"{FUZZ_SEED}\nambiguous": "seed\n"})
        self.assertEqual(self.select_build(), "true")

    def test_runtime_to_fuzz_rename_selects_build(self):
        self.set_up_fuzz_comparison()
        self.commit_files({"src/real.rs": "pub struct Shared;\n"})
        self.git(self.root, "mv", "src/real.rs", "fuzz/fuzz_targets/real.rs")
        self.commit_files({})
        self.assertEqual(self.select_build(), "true")

    def test_missing_base_ref_exits_without_a_skip(self):
        self.commit_files({"crates/music-worker/src/lib.rs": "// fixture\n"})
        selector = self.root / "scripts" / "container-inputs.py"
        selector.parent.mkdir()
        shutil.copyfile(ROOT / "scripts" / "container-inputs.py", selector)
        result = subprocess.run(
            [sys.executable, str(selector),
             "--base-ref", "missing", "--head-ref", "HEAD"],
            cwd=self.root, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 2)
        self.assertIn("selecting a full build", result.stdout)
        self.assertNotIn("false", result.stdout)


class WorkflowSurfaceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = CHECK_YML.read_text()
        cls.on_block = cls.text.split("\njobs:")[0]
        cls.selector = cls.text.split("  container-inputs:")[1].split("\n  container:")[0]
        cls.container = cls.text.split("\n  container:")[1].split("\n  fuzz-compile:")[0]

    def test_no_workflow_level_paths_filter(self):
        # A `paths:` filter under `on.pull_request` would skip the whole
        # workflow (including required checks). Selection is per-job.
        self.assertNotIn("paths:", self.on_block)

    def test_selector_job_exists_and_needs_nothing(self):
        self.assertRegex(self.text, r"(?m)^  container-inputs:\s*$")
        # The selector may wait only on the cheap `job-inputs` PR gate
        # (#3210), never on the test jobs.
        head = self.selector.split("steps:")[0]
        needs = re.findall(r"(?m)^    needs:\s*(.+)$", head)
        self.assertIn(needs, ([], ["job-inputs"], ["[job-inputs]"]),
                      "selector must run without waiting on the test jobs")

    def test_selector_runs_before_container_job(self):
        self.assertLess(self.text.index("  container-inputs:"),
                        self.text.index("\n  container:"))

    def test_selector_exposes_build_output(self):
        self.assertRegex(self.selector, r"(?m)^\s+outputs:\s*$")
        self.assertIn("build:", self.selector)

    def test_selector_checks_out_full_history(self):
        # The base/head SHAs must resolve locally for the diff.
        self.assertIn("fetch-depth: 0", self.selector)

    def test_selector_runs_the_classifier(self):
        self.assertIn("scripts/container-inputs.py", self.selector)
        self.assertIn("pull_request", self.selector)
        self.assertIn("base.sha", self.selector)
        self.assertIn("head.sha", self.selector)

    def test_selector_defaults_to_build(self):
        # Fail-closed end to end: undecidable diffs, missing SHAs and
        # non-PR events all select a full build in the shell step, so a
        # classifier exit code can never silently skip the image.
        self.assertIn("build=true", self.selector)
        self.assertIn("github.event_name", self.selector)

    def test_selector_regressions_run_in_ci(self):
        self.assertIn("test_container_inputs.py", self.selector)

    def test_container_job_waits_on_selector(self):
        self.assertIn("container-inputs", self.container.split("steps:")[0])

    def test_heavy_steps_are_gated_on_build_output(self):
        gated = [line for line in self.container.splitlines()
                 if "container-inputs.outputs.build" in line
                 and "== 'true'" in line]
        # BuildKit, image build, smoke gate, negative proof: all gated.
        self.assertGreaterEqual(len(gated), 4)

    def test_checkout_and_offline_tests_always_run(self):
        head, steps = self.container.split("steps:", 1)
        self.assertNotRegex(head, r"(?m)^\s+if:\s",
                            "job-level if would hide the check; steps gate instead")
        full, sparse, *remaining = re.split(r"(?m)^      - ", steps)[1:]
        setting = "needs.container-inputs.outputs.build"
        pin = r"(?m)^        uses: (actions/checkout@[0-9a-f]{40})\b"
        self.assertRegex(full, rf"(?m)^        if: {re.escape(setting)} != 'false'$")
        self.assertRegex(sparse, rf"(?m)^        if: {re.escape(setting)} == 'false'$")
        full_pin = re.findall(pin, full)
        self.assertEqual(len(full_pin), 1)
        self.assertEqual(re.findall(pin, sparse), full_pin)

        checkout_inputs = ["          fetch-depth: 1", "          persist-credentials: false"]
        self.assertEqual(full.partition("        with:\n")[2].splitlines(), checkout_inputs)
        self.assertEqual(sparse.partition("        with:\n")[2].splitlines(), [
            *checkout_inputs, "          sparse-checkout: |", "            scripts",
            "            .github/workflows",
        ])

        offline_commands = (
            "test_container_smoke.py",
            "test_container_smoke_cleanup_acceptance.py",
            "test_container_smoke_inspect_refusal_acceptance.py",
            "test_container_smoke_budget_acceptance.py",
            "test_container_smoke_fail_paths_acceptance.py",
            "test_container_smoke_inspect_fields_regression.py",
            "test_container_smoke_dry_run_acceptance.py",
            "python3 scripts/test-logging-container.py --self-test",
        )
        for step, command in zip(remaining[:len(offline_commands)], offline_commands, strict=True):
            with self.subTest(command=command):
                self.assertRegex(step, rf"(?m)^        run: .*{re.escape(command)}")
                self.assertNotRegex(step, r"(?m)^        if:\s")

    def test_skip_is_announced(self):
        self.assertIn("container-inputs.outputs.build", self.container)
        self.assertIn("!= 'true'", self.container)

    def test_push_to_main_always_builds(self):
        self.assertIn("github.event_name", self.selector)
        self.assertIn("pull_request", self.selector)
        self.assertIn("build=true", self.selector)

    def test_cache_scope_is_unchanged(self):
        self.assertIn("type=gha,scope=two-bot-runtime-amd64", self.text)


if __name__ == "__main__":
    unittest.main()
