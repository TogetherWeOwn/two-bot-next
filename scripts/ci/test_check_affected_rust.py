"""Offline regressions for the affected-package pre-push command."""

import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

SCRIPTS = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("check_affected_rust", SCRIPTS / "check_affected_rust.py")
check = importlib.util.module_from_spec(SPEC)
with mock.patch.object(sys, "path", [str(SCRIPTS), *sys.path]):
    SPEC.loader.exec_module(check)


class AffectedRustTests(unittest.TestCase):
    def test_diff_includes_renames_deletions_and_worktree_changes(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)

            def git(*args):
                subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "-c", "user.name=Fixture",
                                "-c", "user.email=fixture@example.invalid", *args], cwd=root,
                               check=True, capture_output=True, timeout=10)

            git("init", "--quiet")
            for name in ("old.rs", "deleted.rs", "edited.rs"):
                (root / name).write_text("fn main() {}\n")
            git("add", ".")
            git("commit", "-qm", "base")
            git("mv", "old.rs", "new.rs")
            git("commit", "-qm", "rename")
            git("rm", "deleted.rs")
            (root / "edited.rs").write_text("fn edited() {}\n")
            (root / "new fixture\nname.rs").touch()
            self.assertEqual(check.changed_paths(root, "HEAD^"),
                             ["deleted.rs", "edited.rs", "new fixture\nname.rs", "new.rs", "old.rs"])

    def test_plan_propagates_normal_and_build_edges_then_dev_users(self):
        root = Path("/fixture")

        def dependency(name, kind=None):
            return {"path": str(root / "crates" / name), "kind": kind}

        def package(name, dependencies):
            return {"id": name, "name": name, "dependencies": dependencies,
                    "manifest_path": str(root / "crates" / name / "Cargo.toml")}

        packages = [package("input", []), package("middle", [dependency("input", "build")]),
                    package("library", [dependency("middle")]),
                    package("test-user", [dependency("library", "dev")]),
                    package("unaffected", [dependency("test-user")])]
        metadata = {"packages": packages, "workspace_members": [p["id"] for p in packages]}
        selected, unowned, size = check.select_packages(
            root, ["crates/input/build.rs", "docs/tickets.md", "docs/build-cache.md"], metadata)
        self.assertEqual(selected, ["input", "library", "middle", "test-user"])
        self.assertEqual(unowned, ["docs/tickets.md"])
        self.assertEqual(size, 5)

    def test_checks_pin_each_cargo_command_to_the_selected_packages(self):
        packages = ["two-bot-core", "two-bot-store"]
        fmt, (generate, clippy, tests), database_tests = check.commands(packages)
        self.assertTrue(database_tests)
        self.assertEqual(tests[:4], ["python3", "scripts/local_testdb.py", "exec", "--"])
        self.assertEqual(generate, ["python3", "scripts/generate_command_reference.py"])
        for command in (fmt, clippy, tests):
            self.assertEqual([command[i + 1] for i, flag in enumerate(command) if flag == "-p"], packages)
            self.assertNotIn("--workspace", command)
        self.assertIn("--check", fmt)
        self.assertIn("--all-targets", clippy)
        self.assertIn("two-bot-core/db", tests)

        _, (_, leaf_tests), database_tests = check.commands(["music-worker"])
        self.assertFalse(database_tests)
        self.assertEqual(leaf_tests[:4], ["cargo", "test", "-p", "music-worker"])

    def test_scoped_database_tests_leave_dedicated_fixtures_to_actions(self):
        cases = {
            "two-bot-core": ["cli_write_failure_and_crash_never_publish_prune_or_upload_a_partial_dump"],
            "two-bot-cutover": ["seeded_aggregates_render_exactly_guild_scoped_and_read_only"],
            "two-bot-store": [],
        }
        for package, expected in cases.items():
            with self.subTest(package=package):
                _, checks, _ = check.commands([package])
                tests = checks[-1]
                self.assertEqual([tests[i + 1] for i, flag in enumerate(tests) if flag == "--skip"], expected)

    def test_broad_selection_keeps_clippy_and_defers_the_test_sweep(self):
        packages = ["music-worker", "two-bot", "two-bot-core", "two-bot-cutover", "two-bot-store"]
        _, checks, database_tests = check.commands(packages[:-1])
        self.assertTrue(database_tests)
        self.assertEqual(checks[-1][:4], ["python3", "scripts/local_testdb.py", "exec", "--"])

        _, (generate, clippy), database_tests = check.commands(packages)
        self.assertFalse(database_tests)
        self.assertEqual(generate, ["python3", "scripts/generate_command_reference.py"])
        self.assertEqual([clippy[i + 1] for i, flag in enumerate(clippy) if flag == "-p"], packages)

    def test_offload_requires_the_selected_commit_and_a_clean_worktree(self):
        for status, head in [("?? scratch.rs", "selected"), ("", "other")]:
            with (
                self.subTest(status=status, head=head),
                mock.patch.object(check, "capture", side_effect=[status, head]),
                mock.patch.object(check.subprocess, "run") as run,
            ):
                with self.assertRaisesRegex(ValueError, "commit the worktree"):
                    check.run_offloaded(Path("/fixture"), "selected", [], False)
                run.assert_not_called()
