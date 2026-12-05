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
            root, ["crates/input/build.rs", "docs/cutover-migration-ledger.md", "docs/build-cache.md"], metadata)
        self.assertEqual(selected, ["input", "library", "middle", "test-user"])
        self.assertEqual(unowned, ["docs/cutover-migration-ledger.md"])
        self.assertEqual(size, 5)

    def test_plan_routes_shared_inputs_and_root_test_helpers(self):
        root = Path("/fixture")
        directories = {"two-bot-next": root, "two-bot": root / "crates/bot",
                       "two-bot-core": root / "crates/core", "two-bot-store": root / "crates/store"}
        packages = [{"id": name, "name": name, "manifest_path": str(directory / "Cargo.toml"),
                     "targets": [], "dependencies": []} for name, directory in directories.items()]
        metadata = {"packages": packages, "workspace_members": list(directories)}
        cases = {
            "tests/gateway_lifecycle/support.rs": ["two-bot-next"],
            "docs/observability-event-catalog.md": ["two-bot"],
            "docs/tickets.md": ["two-bot"],
            "crates/store/migrations/example.sql": ["two-bot-core", "two-bot-store"],
            "sql/database_roles.sql": ["two-bot-core"],
        }
        for path, expected in cases.items():
            with self.subTest(path=path):
                self.assertEqual(check.select_packages(root, [path], metadata), (expected, [], len(packages)))

    def test_checks_pin_each_cargo_command_to_the_selected_packages(self):
        packages = ["two-bot-core", "two-bot-store"]
        fmt, (generate, clippy) = check.commands(packages)
        self.assertEqual(generate, ["python3", "scripts/generate_command_reference.py"])
        for command in (fmt, clippy):
            self.assertEqual([command[i + 1] for i, flag in enumerate(command) if flag == "-p"], packages)
            self.assertNotIn("--workspace", command)
        self.assertIn("--check", fmt)
        self.assertIn("--all-targets", clippy)
        self.assertIn("--all-features", clippy)

        _, (leaf_clippy,) = check.commands(["music-worker"])
        self.assertEqual(leaf_clippy[:4], ["cargo", "clippy", "-p", "music-worker"])

    def test_missing_offloader_refuses_host_clippy(self):
        with (
            tempfile.TemporaryDirectory() as temporary,
            mock.patch.object(check.subprocess, "run") as run,
        ):
            with mock.patch.object(check, "BOAT_OFFLOAD", Path(temporary) / "missing"):
                with self.assertRaisesRegex(ValueError, "Use GitHub Actions"):
                    check.run_offloaded(Path(temporary), "selected", [])
            run.assert_not_called()

    def test_prepush_defers_only_missing_boat_verdict_after_formatting(self):
        for error, expected in [(check.BoatUnavailable("no verdict"), 0),
                                (subprocess.CalledProcessError(check.REMOTE_CHECK_FAILED, "boat"), 1)]:
            with (self.subTest(error=error),
                  mock.patch.object(check, "capture", side_effect=["/fixture", "head", '{"packages": []}']),
                  mock.patch.object(check, "changed_paths", return_value=["crates/leaf/src/lib.rs"]),
                  mock.patch.object(check, "select_packages", return_value=(["leaf"], [], 2)),
                  mock.patch.object(check, "run_offloaded", side_effect=error),
                  mock.patch.object(check.subprocess, "run") as run):
                self.assertEqual(check.main(["--prepush"]), expected)
                self.assertEqual(run.call_args.args[0], ["cargo", "fmt", "-p", "leaf", "--", "--check"])

    def test_offload_requires_the_selected_commit_and_a_clean_worktree(self):
        for status, head in [("?? scratch.rs", "selected"), ("", "other")]:
            with (
                self.subTest(status=status, head=head),
                mock.patch.object(check, "BOAT_OFFLOAD", Path(__file__)),
                mock.patch.object(check, "capture", side_effect=[status, head]),
                mock.patch.object(check.subprocess, "run") as run,
            ):
                with self.assertRaisesRegex(ValueError, "commit the worktree"):
                    check.run_offloaded(Path("/fixture"), "selected", [])
                run.assert_not_called()
