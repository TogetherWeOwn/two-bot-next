#!/usr/bin/env python3
"""Tests for the shared Rust check definition and worktree hook wiring."""

import os
from pathlib import Path
import pty
import shutil
import signal
import stat
import subprocess
import tempfile
import time
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
GIT_ENV_STRIP = (
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_NOSYSTEM",
    "TWO_BOT_PREPUSH_CHAINING",
    "TWO_BOT_PREPUSH_STAMP",
    "TWO_BOT_PREPUSH_UPDATES",
    "TWO_BOT_PREPUSH_REMOTE",
    "TWO_BOT_BASE_REF",
    "TWO_BOT_PREPUSH_STATE_DIR",
    "TWO_BOT_PREPUSH_TARGET_DIR",
    "TWO_BOT_PREPUSH_NO_FETCH",
    "TWO_BOT_PREPUSH_BOAT_ID",
    "TWO_BOT_TOOLCHAIN_READY",
    "CARGO_TARGET_DIR",
)


def clean_git_env(extra=None):
    env = {k: v for k, v in os.environ.items() if k not in GIT_ENV_STRIP}
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CONFIG_GLOBAL"] = "/dev/null"
    env["GIT_TERMINAL_PROMPT"] = "0"
    if extra:
        env.update(extra)
    return env


def git(cwd, *args, env=None, check=True):
    return subprocess.run(
        ["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid", *args],
        cwd=cwd,
        env=env or clean_git_env(),
        check=check,
        capture_output=True,
        text=True,
        timeout=30,
    )


def write_exec(path, content):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(0o755)


class SharedDefinitionContractTests(unittest.TestCase):
    def test_ci_makefile_and_hooks_share_one_rust_check_script(self):
        script = ROOT / ".config/rust-checks.sh"
        self.assertTrue(script.is_file())
        self.assertTrue(script.stat().st_mode & stat.S_IXUSR)

        for rel in (".githooks/pre-push", ".githooks/install.sh", "scripts/prepush"):
            path = ROOT / rel
            self.assertTrue(path.is_file(), rel)
            self.assertTrue(path.stat().st_mode & stat.S_IXUSR, rel)

        ci = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8"))
        rust_steps = {
            step["name"]: step.get("run", "")
            for step in ci["jobs"]["rust"]["steps"]
            if "name" in step
        }
        self.assertIn("bash .config/rust-checks.sh fmt", rust_steps["Check formatting"])
        self.assertIn("bash .config/rust-checks.sh check-bot-test", rust_steps["Start the build beside the lints"])
        self.assertIn("bash .config/rust-checks.sh clippy-workspace", rust_steps["Check lints"])
        self.assertIn("bash .config/rust-checks.sh clippy-core-db", rust_steps["Check lints (two-bot-core with db only)"])
        self.assertIn("bash .config/rust-checks.sh rustdoc", rust_steps["Check rustdoc"])

        for step_name in (
            "Check formatting",
            "Check lints",
            "Check lints (two-bot-core with db only)",
            "Check rustdoc",
        ):
            self.assertNotIn("cargo ", rust_steps[step_name], step_name)

        makefile = (ROOT / "Makefile").read_text(encoding="utf-8")
        self.assertIn("bash .githooks/install.sh", makefile)
        self.assertIn("bash .config/rust-checks.sh fmt", makefile)
        self.assertIn("bash .config/rust-checks.sh lint", makefile)
        self.assertIn("bash .config/rust-checks.sh all", makefile)

        setup_wt = (ROOT / "scripts/setup-worktree.sh").read_text(encoding="utf-8")
        self.assertIn(".githooks/install.sh", setup_wt)

    def test_clippy_and_rustdoc_deny_warnings(self):
        with tempfile.TemporaryDirectory() as td:
            log = Path(td) / "cargo.log"
            write_exec(
                Path(td) / "bin/cargo",
                f"#!/usr/bin/env bash\necho \"RUSTDOCFLAGS=${{RUSTDOCFLAGS:-}} cargo $*\" >> {log}\n",
            )
            env = clean_git_env({"PATH": f"{td}/bin:{os.environ['PATH']}"})
            env.pop("RUSTDOCFLAGS", None)
            for check, denied in (
                ("clippy-workspace", r"cargo clippy .* -- (?:.* )?-D warnings(?:\s|$)"),
                ("clippy-core-db", r"cargo clippy .* -- (?:.* )?-D warnings(?:\s|$)"),
                ("rustdoc", r"RUSTDOCFLAGS=-D warnings cargo doc "),
            ):
                with self.subTest(check=check):
                    log.write_text("", encoding="utf-8")
                    subprocess.run(
                        ["bash", str(ROOT / ".config/rust-checks.sh"), check], cwd=td, env=env, check=True, timeout=30
                    )
                    commands = log.read_text(encoding="utf-8").splitlines()
                    self.assertTrue(commands)
                    for command in commands:
                        self.assertRegex(command, denied)

    def test_keep_only_rust_retains_shared_rust_checks_script(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            for rel in (".github/actions/ci-inputs", ".github/ci-inputs"):
                shutil.copytree(ROOT / rel, repo / rel)
            shutil.copy2(ROOT / ".config/rust-checks.sh", (repo / ".config").mkdir() or repo / ".config/rust-checks.sh")
            git(repo, "init", "-q")
            git(repo, "add", "--all")
            git(repo, "commit", "-q", "-m", "init")
            subprocess.run(
                ["bash", ".github/actions/ci-inputs/inputs.sh", "keep-only", "rust"],
                cwd=repo,
                env=clean_git_env(),
                check=True,
                timeout=30,
            )
            self.assertTrue((repo / ".config/rust-checks.sh").is_file())


class HookInstallAndChainingTests(unittest.TestCase):
    def make_repo_with_remote(self, td, stub_rust_checks=None):
        base = Path(td)
        remote = base / "remote.git"
        repo = base / "repo"
        git(base, "init", "--bare", "-q", str(remote))
        git(base, "init", "-q", "-b", "main", str(repo))
        git(repo, "remote", "add", "origin", str(remote))

        for rel in (".githooks/install.sh", ".githooks/pre-push", ".githooks/pre-commit", "scripts/prepush"):
            dst = repo / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / rel, dst)
        if stub_rust_checks is None:
            dst = repo / ".config/rust-checks.sh"
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / ".config/rust-checks.sh", dst)
        else:
            write_exec(repo / ".config/rust-checks.sh", stub_rust_checks)

        (repo / "README.md").write_text("init\n", encoding="utf-8")
        git(repo, "add", "--all")
        git(repo, "commit", "-q", "-m", "init")
        git(repo, "push", "-q", "-u", "origin", "main")
        return repo, remote

    def test_install_without_existing_hooks_wires_githooks_directly(self):
        with tempfile.TemporaryDirectory() as td:
            log = Path(td) / "hook.log"
            stub = f"#!/usr/bin/env bash\necho \"prepush:$*\" >> {log}\nexit 0\n"
            repo, _ = self.make_repo_with_remote(td, stub)
            subprocess.run(["bash", ".githooks/install.sh"], cwd=repo, env=clean_git_env(), check=True, timeout=30)
            self.assertEqual(git(repo, "config", "--get", "core.hooksPath").stdout.strip(), ".githooks")

            git(repo, "checkout", "-q", "-b", "feat/clean")
            (repo / "README.md").write_text("updated\n", encoding="utf-8")
            git(repo, "add", "README.md")
            git(repo, "commit", "-q", "--no-verify", "-m", "update")
            git(repo, "push", "-q", "origin", "feat/clean")
            self.assertEqual(log.read_text(encoding="utf-8").splitlines(), ["prepush:prepush origin " + str(Path(td) / "remote.git")])

    def test_install_chains_third_party_hooks_preserves_secret_refusal_and_runs_once(self):
        with tempfile.TemporaryDirectory() as td:
            log = Path(td) / "events.log"
            global_hooks = Path(td) / "global-hooks"
            global_cfg = Path(td) / "gitconfig"
            write_exec(
                global_hooks / "commit-msg",
                f"#!/usr/bin/env bash\necho commit-msg >> {log}\n",
            )
            write_exec(
                global_hooks / "pre-push",
                f"""#!/usr/bin/env bash
set -euo pipefail
echo upstream-pre-push >> {log}
if [ "${{SIMULATE_SECRET_BLOCK:-0}}" = "1" ]; then
  echo "Push blocked: secret marker" >&2
  exit 1
fi
""",
            )
            global_cfg.write_text(f"[core]\n\thooksPath = {global_hooks}\n", encoding="utf-8")
            env = clean_git_env({"GIT_CONFIG_GLOBAL": str(global_cfg)})

            stub = f"""#!/usr/bin/env bash
set -euo pipefail
echo tracked-pre-push >> {log}
if [ "${{SIMULATE_LINT_FAIL:-0}}" = "1" ]; then
  exit 1
fi
"""
            repo, remote = self.make_repo_with_remote(td, stub)
            wt = Path(td) / "wt-1"
            git(repo, "worktree", "add", "-q", "-b", "feat/wt", str(wt), "main", env=env)

            for _ in range(2):
                subprocess.run(["bash", ".githooks/install.sh"], cwd=wt, env=env, check=True, timeout=30)

            self.assertEqual(git(repo, "config", "--get", "core.hooksPath", env=env).stdout.strip(), str(global_hooks))
            self.assertIn("two-bot-chained-hooks", git(wt, "config", "--get", "core.hooksPath", env=env).stdout.strip())

            (wt / "README.md").write_text("from wt\n", encoding="utf-8")
            git(wt, "add", "README.md", env=env)
            git(wt, "commit", "-q", "-m", "wt change", env=env)
            self.assertEqual(log.read_text(encoding="utf-8").splitlines(), ["commit-msg"])

            log.write_text("", encoding="utf-8")
            blocked = git(wt, "push", "origin", "feat/wt", env={**env, "SIMULATE_SECRET_BLOCK": "1"}, check=False)
            self.assertNotEqual(blocked.returncode, 0)
            self.assertEqual(log.read_text(encoding="utf-8").splitlines(), ["upstream-pre-push"])
            self.assertEqual(git(remote, "branch", "--list", "feat/wt").stdout.strip(), "")

            log.write_text("", encoding="utf-8")
            failed = git(wt, "push", "origin", "feat/wt", env={**env, "SIMULATE_LINT_FAIL": "1"}, check=False)
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(log.read_text(encoding="utf-8").splitlines(), ["upstream-pre-push", "tracked-pre-push"])
            self.assertEqual(git(remote, "branch", "--list", "feat/wt").stdout.strip(), "")

            log.write_text("", encoding="utf-8")
            git(wt, "push", "-q", "origin", "feat/wt", env=env)
            self.assertEqual(log.read_text(encoding="utf-8").splitlines(), ["upstream-pre-push", "tracked-pre-push"])
            self.assertIn("feat/wt", git(remote, "branch", "--list", "feat/wt").stdout)

    def test_chaining_with_legacy_two_bot_hooks_and_global_dispatcher_runs_gate_exactly_once(self):
        with tempfile.TemporaryDirectory() as td:
            log = Path(td) / "events.log"
            legacy_dir = Path(td) / "two-bot-hooks"
            write_exec(
                legacy_dir / "pre-push.previous",
                f"""#!/usr/bin/env bash
set -euo pipefail
echo global-never-public >> {log}
if git cat-file -e HEAD:.githooks/pre-push 2>/dev/null; then
  root="$(git rev-parse --show-toplevel)"
  refs="$(mktemp)"
  trap 'rm -f -- "$refs"' EXIT
  cat > "$refs"
  "$root/.githooks/pre-push" "$@" < "$refs"
fi
echo global-lfs >> {log}
""",
            )
            write_exec(
                legacy_dir / "pre-push",
                f"""#!/usr/bin/env bash
set -euo pipefail
[ "${{TWO_BOT_PREPUSH_CHAINING:-}}" != 1 ] || exit 0
echo legacy-never-public >> {log}
updates="$(mktemp)"
trap 'rm -f -- "$updates"' EXIT
cat > "$updates"
if git cat-file -e HEAD:.githooks/pre-push 2>/dev/null; then
  scripts/prepush --push < "$updates"
fi
if [ -x "$0.previous" ]; then
  TWO_BOT_PREPUSH_CHAINING=1 "$0.previous" "$@" < "$updates"
fi
""",
            )

            stub = f"#!/usr/bin/env bash\necho rust-check-ran >> {log}\n"
            repo, _ = self.make_repo_with_remote(td, stub)
            git(repo, "config", "core.hooksPath", str(legacy_dir))
            wt = Path(td) / "wt-legacy"
            git(repo, "worktree", "add", "-q", "-b", "feat/legacy", str(wt), "main")
            subprocess.run(["bash", ".githooks/install.sh"], cwd=wt, env=clean_git_env(), check=True, timeout=30)

            (wt / "README.md").write_text("legacy chain test\n", encoding="utf-8")
            git(wt, "add", "README.md")
            git(wt, "commit", "-q", "--no-verify", "-m", "change")
            git(wt, "push", "-q", "origin", "feat/legacy")

            events = log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(events.count("rust-check-ran"), 1, events)
            self.assertIn("legacy-never-public", events)
            self.assertIn("global-never-public", events)
            self.assertIn("global-lfs", events)

    def test_install_keeps_hooks_from_the_default_directory(self):
        with tempfile.TemporaryDirectory() as td:
            log = Path(td) / "events.log"
            repo, _ = self.make_repo_with_remote(td, f"#!/usr/bin/env bash\necho rust-check >> {log}\n")
            for name in ("post-commit", "pre-push", "commit-msg.sample"):
                write_exec(repo / ".git/hooks" / name, f"#!/bin/sh\necho default-{name} >> {log}\n")
            wt = Path(td) / "wt"
            git(repo, "worktree", "add", "-q", "-b", "feat/wt", str(wt), "main")

            for branch, checkout in (("feat/wt", wt), ("main", repo)):
                with self.subTest(checkout=branch):
                    log.write_text("", encoding="utf-8")
                    for _ in range(2):
                        subprocess.run(["bash", ".githooks/install.sh"], cwd=checkout, env=clean_git_env(), check=True, timeout=30)
                    (checkout / "README.md").write_text(f"{branch}\n", encoding="utf-8")
                    git(checkout, "commit", "-q", "--no-verify", "-a", "-m", "change")
                    git(checkout, "push", "-q", "origin", branch)
                    self.assertEqual(
                        log.read_text(encoding="utf-8").splitlines(),
                        ["default-post-commit", "default-pre-push", "rust-check"],
                    )

    def make_bare_repo_with_worktree(self, base):
        seed, bare, wt = base / "seed", base / "bare.git", base / "wt"
        write_exec(base / "upstream/commit-msg", "#!/bin/sh\nexit 0\n")
        git(base, "init", "-q", "-b", "main", str(seed))
        for rel in (".githooks/install.sh", ".githooks/pre-push", "scripts/prepush"):
            (seed / rel).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / rel, seed / rel)
        git(seed, "add", "--all")
        git(seed, "commit", "-q", "-m", "init")
        git(base, "clone", "--bare", "-q", str(seed), str(bare))
        git(bare, "config", "core.hooksPath", str(base / "upstream"))
        git(bare, "worktree", "add", "-q", "-b", "feat/wt", str(wt), "main")
        return bare, wt

    def install(self, checkout, **env):
        return subprocess.run(
            ["bash", ".githooks/install.sh"],
            cwd=checkout,
            env=clean_git_env(env),
            capture_output=True,
            text=True,
            timeout=30,
        )

    def installed_state(self, bare):
        paths = [bare / "config", bare / "config.worktree", bare / "worktrees/wt/config.worktree"]
        paths += (bare / "worktrees/wt/two-bot-chained-hooks").glob("*")
        return {
            str(path.relative_to(bare)): (path.stat().st_mode, sorted(path.read_text(encoding="utf-8").splitlines()))
            for path in paths
            if path.is_file()
        }

    def test_next_install_repairs_one_killed_before_any_command(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            bare, wt = self.make_bare_repo_with_worktree(base)
            killer = base / "kill.sh"
            killer.write_text(
                """step=0
kill_at_step() {
  [ "$BASH_SUBSHELL" -eq 0 ] || return 0
  step=$((step + 1))
  if [ "$step" -eq "$KILL_AT_STEP" ]; then kill -KILL $$; fi
}
set -T
trap kill_at_step DEBUG
""",
                encoding="utf-8",
            )
            shutil.copytree(bare, base / "first install")
            self.assertEqual(self.install(wt).returncode, 0)
            shutil.copytree(bare, base / "reinstall")
            clean = self.installed_state(bare)

            for start in ("first install", "reinstall"):
                with self.subTest(start=start):
                    unrepaired = []
                    for step in range(1, 1000):
                        shutil.rmtree(bare)
                        shutil.copytree(base / start, bare)
                        killed = self.install(wt, BASH_ENV=str(killer), KILL_AT_STEP=str(step))
                        if killed.returncode == 0:
                            break
                        self.assertEqual(killed.returncode, -signal.SIGKILL, killed.stderr)
                        repair = self.install(wt)
                        if repair.returncode != 0 or self.installed_state(bare) != clean:
                            unrepaired.append(f"step {step}: exit {repair.returncode} {repair.stderr}")
                    self.assertGreater(step, 20)
                    self.assertEqual(unrepaired, [])

    def test_install_repairs_a_worktree_whose_upstream_path_was_lost(self):
        for lost in ("missing", "empty"):
            with self.subTest(upstream_path=lost), tempfile.TemporaryDirectory() as td:
                bare, wt = self.make_bare_repo_with_worktree(Path(td))
                self.install(wt).check_returncode()
                clean = self.installed_state(bare)
                chained = bare / "worktrees/wt/two-bot-chained-hooks"
                for path in chained.glob("*"):
                    path.unlink()
                if lost == "empty":
                    (chained / ".upstream-hooks-path").touch()
                repair = self.install(wt)
                self.assertEqual(repair.returncode, 0, repair.stderr)
                self.assertEqual(self.installed_state(bare), clean)

    def test_push_is_refused_when_its_branch_moves_after_the_check(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            log = base / "checked.log"
            repo, remote = self.make_repo_with_remote(td, f"#!/usr/bin/env bash\ncat >> {log}\n")
            git(repo, "branch", "feat/moves")
            (repo / "README.md").write_text("later\n", encoding="utf-8")
            git(repo, "commit", "-q", "-a", "-m", "later")
            later = git(repo, "rev-parse", "HEAD").stdout.strip()
            write_exec(
                base / "upstream/pre-push",
                f'#!/bin/sh\n.githooks/pre-push "$@" || exit 1\ngit update-ref refs/heads/feat/moves {later}\n',
            )
            git(repo, "config", "core.hooksPath", str(base / "upstream"))
            self.install(repo).check_returncode()

            moved = git(repo, "push", "origin", "feat/moves", check=False)
            self.assertNotEqual(moved.returncode, 0, moved.stderr)
            self.assertIn("refs/heads/feat/moves moved", moved.stderr)
            self.assertNotIn(later, log.read_text(encoding="utf-8"))
            self.assertEqual(git(remote, "branch", "--list", "feat/moves").stdout.strip(), "")

            git(repo, "push", "-q", "origin", "feat/moves")
            self.assertIn(later, log.read_text(encoding="utf-8"))
            self.assertEqual(git(remote, "rev-parse", "feat/moves").stdout.strip(), later)
            git(repo, "push", "-q", "origin", ":feat/moves")
            self.assertEqual(git(remote, "branch", "--list", "feat/moves").stdout.strip(), "")

    def test_failed_repository_check_blocks_push_when_upstream_hook_loses_its_result(self):
        upstream_hooks = {
            "output after the check": '.githooks/pre-push "$@"\necho done',
            "failure ignored": "scripts/prepush --push || true\nexit 0",
            "checked twice": '.githooks/pre-push "$@" || true\nscripts/prepush --push || true',
            "updates already read": 'while read -r _; do :; done\n.githooks/pre-push "$@"\necho done',
            "check killed": 'setsid -w env KILL_CHECK=1 .githooks/pre-push "$@"\necho done',
            "nested push": '[ "$1" = mirror ] || git push -q mirror HEAD:refs/heads/mirrored\necho done',
            "not delegated": "echo done",
        }
        checked_refs = {"nested push": ["refs/heads/mirrored", "refs/heads/feat/wt"]}
        for name, body in upstream_hooks.items():
            with self.subTest(upstream=name), tempfile.TemporaryDirectory() as td:
                base = Path(td)
                log = base / "checked.log"
                stub = f"""#!/usr/bin/env bash
set -euo pipefail
if [ "${{KILL_CHECK:-0}}" = 1 ]; then kill -KILL 0; fi
while read -r _ _ remote_ref _; do
  echo "$remote_ref" >> {log}
  if [ "$remote_ref" = "${{FAIL_REF:-}}" ]; then exit 17; fi
done
"""
                repo, remote = self.make_repo_with_remote(td, stub)
                git(base, "init", "--bare", "-q", str(base / "mirror.git"))
                git(repo, "remote", "add", "mirror", str(base / "mirror.git"))
                write_exec(base / "upstream/pre-push", f"#!/bin/sh\n{body}\n")
                git(repo, "config", "core.hooksPath", str(base / "upstream"))
                wt = base / "wt"
                git(repo, "worktree", "add", "-q", "-b", "feat/wt", str(wt), "main")
                subprocess.run(["bash", ".githooks/install.sh"], cwd=wt, env=clean_git_env(), check=True, timeout=30)
                (wt / "README.md").write_text("change\n", encoding="utf-8")
                git(wt, "commit", "-q", "--no-verify", "-a", "-m", "change")

                failing = clean_git_env({"FAIL_REF": "refs/heads/feat/wt"})
                refused = git(wt, "push", "origin", "feat/wt", env=failing, check=False)
                self.assertNotEqual(refused.returncode, 0, refused.stderr)
                self.assertEqual(git(remote, "branch", "--list", "feat/wt").stdout.strip(), "")

                log.write_text("", encoding="utf-8")
                git(base / "mirror.git", "update-ref", "-d", "refs/heads/mirrored")
                git(wt, "push", "-q", "origin", "feat/wt")
                self.assertIn("feat/wt", git(remote, "branch", "--list", "feat/wt").stdout)
                self.assertEqual(
                    log.read_text(encoding="utf-8").splitlines(),
                    checked_refs.get(name, ["refs/heads/feat/wt"]),
                )

    def test_install_expands_tilde_core_hooks_path_and_preserves_blocking_hooks(self):
        with tempfile.TemporaryDirectory() as td:
            fake_home = Path(td) / "home"
            tilde_hooks = fake_home / ".config/git/hooks"
            log = Path(td) / "tilde.log"
            write_exec(tilde_hooks / "commit-msg", f"#!/usr/bin/env bash\necho commit-msg >> {log}\n")
            write_exec(
                tilde_hooks / "pre-push",
                f"#!/usr/bin/env bash\necho secret-block >> {log}\nexit 1\n",
            )
            global_cfg = Path(td) / "gitconfig"
            global_cfg.write_text("[core]\n\thooksPath = ~/.config/git/hooks\n", encoding="utf-8")
            env = clean_git_env({"HOME": str(fake_home), "GIT_CONFIG_GLOBAL": str(global_cfg)})

            stub = f"#!/usr/bin/env bash\necho rust-check >> {log}\n"
            repo, remote = self.make_repo_with_remote(td, stub)
            wt = Path(td) / "wt-tilde"
            git(repo, "worktree", "add", "-q", "-b", "feat/tilde", str(wt), "main", env=env)
            subprocess.run(["bash", ".githooks/install.sh"], cwd=wt, env=env, check=True, timeout=30)

            (wt / "README.md").write_text("tilde test\n", encoding="utf-8")
            git(wt, "add", "README.md", env=env)
            git(wt, "commit", "-q", "-m", "tilde commit", env=env)
            self.assertEqual(log.read_text(encoding="utf-8").splitlines(), ["commit-msg"])

            log.write_text("", encoding="utf-8")
            blocked = git(wt, "push", "origin", "feat/tilde", env=env, check=False)
            self.assertNotEqual(blocked.returncode, 0)
            self.assertEqual(log.read_text(encoding="utf-8").splitlines(), ["secret-block"])
            self.assertEqual(git(remote, "branch", "--list", "feat/tilde").stdout.strip(), "")

    def test_legacy_two_bot_hooks_without_remote_arg_still_fetches_live_origin_main(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            remote = base / "remote.git"
            repo = base / "repo"
            clone2 = base / "clone2"
            legacy_dir = base / "two-bot-hooks"
            git(base, "init", "--bare", "-q", str(remote))
            git(base, "init", "-q", "-b", "main", str(repo))
            git(repo, "remote", "add", "origin", str(remote))

            for rel in (
                ".github/actions/ci-inputs/inputs.sh",
                ".config/rust-checks.sh",
                ".githooks/install.sh",
                ".githooks/pre-push",
                "scripts/prepush",
            ):
                dst = repo / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(ROOT / rel, dst)

            (repo / ".github/ci-inputs").mkdir(parents=True, exist_ok=True)
            (repo / ".github/ci-inputs/not-rust.txt").write_text("docs\n", encoding="utf-8")
            (repo / "src").mkdir(parents=True, exist_ok=True)
            (repo / "src/lib.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
            (repo / "Cargo.toml").write_text("[package]\nname = \"demo\"\nversion = \"0.1.0\"\n", encoding="utf-8")
            git(repo, "add", "--all")
            git(repo, "commit", "-q", "-m", "initial")
            git(repo, "push", "-q", "-u", "origin", "main")

            write_exec(
                legacy_dir / "pre-push",
                """#!/usr/bin/env bash
set -euo pipefail
updates="$(mktemp)"
trap 'rm -f -- "$updates"' EXIT
cat > "$updates"
if git cat-file -e HEAD:.githooks/pre-push 2>/dev/null; then
  scripts/prepush --push < "$updates"
fi
""",
            )
            git(repo, "config", "core.hooksPath", str(legacy_dir))
            wt = base / "wt-stale"
            git(repo, "worktree", "add", "-q", "-b", "feat/stale-live-main", str(wt), "main")
            git(wt, "config", "branch.feat/stale-live-main.t3-merge-base-ref", "refs/remotes/origin/main")
            subprocess.run(["bash", ".githooks/install.sh"], cwd=wt, env=clean_git_env(), check=True, timeout=30)

            git(base, "clone", "-q", "-b", "main", str(remote), str(clone2))
            (clone2 / "src/main_break.rs").write_text("// REMOVED_ON_LIVE_MAIN\n", encoding="utf-8")
            git(clone2, "add", "src/main_break.rs")
            git(clone2, "commit", "-q", "--no-verify", "-m", "advance live main")
            git(clone2, "push", "-q", "--no-verify", "origin", "main")

            bin_dir = base / "stub-bin"
            bin_dir.mkdir(exist_ok=True)
            write_exec(
                bin_dir / "cargo",
                """#!/usr/bin/env bash
set -euo pipefail
if [ "${1:-}" = "metadata" ]; then
  printf '{"packages":[{"name":"demo"}]}\\n'
  exit 0
fi
if grep -q 'REMOVED_ON_LIVE_MAIN' src/main_break.rs 2>/dev/null; then
  echo "error[E0433]: symbol removed on live origin/main" >&2
  exit 101
fi
""",
            )
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
            (wt / "src/lib.rs").write_text("pub fn uses_old() {}\n", encoding="utf-8")
            git(wt, "add", "src/lib.rs", env=env)
            git(wt, "commit", "-q", "--no-verify", "-m", "stale branch commit", env=env)

            res = git(wt, "push", "origin", "feat/stale-live-main", env=env, check=False)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("symbol removed on live origin/main", res.stderr)
            self.assertEqual(git(remote, "branch", "--list", "feat/stale-live-main").stdout.strip(), "")

    def test_install_in_main_checkout_then_linked_worktree_runs_gate_once(self):
        with tempfile.TemporaryDirectory() as td:
            log = Path(td) / "double.log"
            global_hooks = Path(td) / "global-hooks"
            global_cfg = Path(td) / "gitconfig"
            write_exec(global_hooks / "pre-push", f"#!/usr/bin/env bash\necho global-pre-push >> {log}\n")
            global_cfg.write_text(f"[core]\n\thooksPath = {global_hooks}\n", encoding="utf-8")
            env = clean_git_env({"GIT_CONFIG_GLOBAL": str(global_cfg)})

            stub = f"#!/usr/bin/env bash\necho rust-check-ran >> {log}\n"
            repo, _ = self.make_repo_with_remote(td, stub)
            subprocess.run(["bash", ".githooks/install.sh"], cwd=repo, env=env, check=True, timeout=30)

            wt = Path(td) / "wt-after-main"
            git(repo, "worktree", "add", "-q", "-b", "feat/after-main", str(wt), "main", env=env)
            subprocess.run(["bash", ".githooks/install.sh"], cwd=wt, env=env, check=True, timeout=30)

            (wt / "README.md").write_text("wt change\n", encoding="utf-8")
            git(wt, "add", "README.md", env=env)
            git(wt, "commit", "-q", "--no-verify", "-m", "change", env=env)
            git(wt, "push", "-q", "origin", "feat/after-main", env=env)

            self.assertEqual(log.read_text(encoding="utf-8").splitlines(), ["global-pre-push", "rust-check-ran"])

    def test_install_in_linked_worktree_of_bare_repo_preserves_bare_and_other_worktrees(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            seed = base / "seed"
            bare = base / "bare.git"
            remote = base / "remote.git"
            wt1 = base / "wt1"
            wt2 = base / "wt2"
            wt3 = base / "wt3"
            log = base / "bare-hooks.log"
            upstream_hooks = base / "upstream-hooks"

            write_exec(upstream_hooks / "commit-msg", f"#!/usr/bin/env bash\necho upstream-commit-msg >> {log}\n")
            write_exec(upstream_hooks / "pre-push", f"#!/usr/bin/env bash\necho upstream-pre-push >> {log}\n")

            git(base, "init", "--bare", "-q", str(remote))
            git(base, "init", "-q", "-b", "main", str(seed))
            for rel in (".githooks/install.sh", ".githooks/pre-push", ".githooks/pre-commit", "scripts/prepush"):
                dst = seed / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(ROOT / rel, dst)
            write_exec(seed / ".config/rust-checks.sh", f"#!/usr/bin/env bash\necho tracked-rust-check >> {log}\n")
            (seed / "README.md").write_text("bare seed\n", encoding="utf-8")
            git(seed, "add", "--all")
            git(seed, "commit", "-q", "-m", "init")

            git(base, "clone", "--bare", "-q", str(seed), str(bare))
            git(bare, "remote", "set-url", "origin", str(remote))
            git(bare, "push", "-q", "origin", "main")
            git(bare, "config", "core.hooksPath", str(upstream_hooks))
            git(bare, "worktree", "add", "-q", "-b", "feat/wt1", str(wt1), "main")
            git(bare, "worktree", "add", "-q", "-b", "feat/wt2", str(wt2), "main")

            for _ in range(2):
                subprocess.run(["bash", ".githooks/install.sh"], cwd=wt1, env=clean_git_env(), check=True, timeout=30)

            self.assertEqual(git(bare, "rev-parse", "--is-bare-repository").stdout.strip(), "true")
            self.assertEqual(git(bare, "fsck", "--full").returncode, 0)
            self.assertEqual(git(wt1, "status", "--porcelain").returncode, 0)
            self.assertEqual(git(wt2, "status", "--porcelain").returncode, 0)
            self.assertIn("two-bot-chained-hooks", git(wt1, "config", "--get", "core.hooksPath").stdout.strip())
            self.assertEqual(git(wt2, "config", "--get", "core.hooksPath").stdout.strip(), str(upstream_hooks))

            git(bare, "worktree", "add", "-q", "-b", "feat/wt3", str(wt3), "main")
            self.assertEqual(git(wt3, "status", "--porcelain").returncode, 0)
            self.assertEqual(git(wt3, "config", "--get", "core.hooksPath").stdout.strip(), str(upstream_hooks))

            (wt1 / "README.md").write_text("wt1 edit\n", encoding="utf-8")
            git(wt1, "add", "README.md")
            git(wt1, "commit", "-q", "-m", "wt1 commit")
            git(wt1, "push", "-q", "origin", "feat/wt1")
            self.assertEqual(
                log.read_text(encoding="utf-8").splitlines(),
                ["upstream-commit-msg", "upstream-pre-push", "tracked-rust-check"],
            )

            log.write_text("", encoding="utf-8")
            (wt2 / "README.md").write_text("wt2 edit\n", encoding="utf-8")
            git(wt2, "add", "README.md")
            git(wt2, "commit", "-q", "-m", "wt2 commit")
            git(wt2, "push", "-q", "origin", "feat/wt2")
            self.assertEqual(
                log.read_text(encoding="utf-8").splitlines(),
                ["upstream-commit-msg", "upstream-pre-push"],
            )

    def test_install_in_linked_bare_worktree_without_existing_hooks_isolates_worktree(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            seed = base / "seed"
            bare = base / "bare.git"
            wt1 = base / "wt1"
            wt2 = base / "wt2"

            git(base, "init", "-q", "-b", "main", str(seed))
            for rel in (".githooks/install.sh", ".githooks/pre-push", ".githooks/pre-commit", "scripts/prepush"):
                dst = seed / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(ROOT / rel, dst)
            write_exec(seed / ".config/rust-checks.sh", "#!/usr/bin/env bash\nexit 0\n")
            (seed / "README.md").write_text("bare unset\n", encoding="utf-8")
            git(seed, "add", "--all")
            git(seed, "commit", "-q", "-m", "init")

            git(base, "clone", "--bare", "-q", str(seed), str(bare))
            git(bare, "worktree", "add", "-q", "-b", "feat/wt1", str(wt1), "main")
            git(bare, "worktree", "add", "-q", "-b", "feat/wt2", str(wt2), "main")

            subprocess.run(["bash", ".githooks/install.sh"], cwd=wt1, env=clean_git_env(), check=True, timeout=30)

            self.assertEqual(git(bare, "rev-parse", "--is-bare-repository").stdout.strip(), "true")
            self.assertEqual(git(wt1, "status", "--porcelain").returncode, 0)
            self.assertEqual(git(wt2, "status", "--porcelain").returncode, 0)
            self.assertEqual(git(wt1, "config", "--get", "core.hooksPath").stdout.strip(), ".githooks")
            self.assertNotEqual(git(wt2, "config", "--get", "core.hooksPath", check=False).returncode, 0)

    def test_install_chained_hooks_preserve_dollar_zero_for_adjacent_files_and_replace_symlinks(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            log = base / "adj.log"
            upstream_hooks = base / "upstream-hooks"
            (upstream_hooks / "lib").mkdir(parents=True)
            (upstream_hooks / "helper.sh").write_text(f"echo helper-loaded >> {log}\n", encoding="utf-8")
            (upstream_hooks / "lib/token.txt").write_text("policy-ok\n", encoding="utf-8")
            upstream_cm_body = f"""#!/usr/bin/env bash
set -euo pipefail
dir="$(dirname "$0")"
source "$dir/helper.sh"
cat "$dir/lib/token.txt" >> {log}
"""
            write_exec(upstream_hooks / "commit-msg", upstream_cm_body)
            write_exec(upstream_hooks / "post-commit.previous", f"#!/usr/bin/env bash\necho post-prev >> {log}\n")
            write_exec(
                upstream_hooks / "post-commit",
                f'#!/usr/bin/env bash\nset -euo pipefail\necho post-main >> {log}\nexec "$0.previous" "$@"\n',
            )

            stub = f"#!/usr/bin/env bash\necho tracked-pre-push >> {log}\n"
            repo, _ = self.make_repo_with_remote(td, stub)
            git(repo, "config", "core.hooksPath", str(upstream_hooks))
            wt = base / "wt-adj"
            git(repo, "worktree", "add", "-q", "-b", "feat/adj", str(wt), "main")

            wt_git_dir = Path(git(wt, "rev-parse", "--absolute-git-dir").stdout.strip())
            chained = wt_git_dir / "two-bot-chained-hooks"
            chained.mkdir(parents=True)
            os.symlink(upstream_hooks / "commit-msg", chained / "commit-msg")

            subprocess.run(["bash", ".githooks/install.sh"], cwd=wt, env=clean_git_env(), check=True, timeout=30)

            self.assertFalse((chained / "commit-msg").is_symlink())
            self.assertEqual((upstream_hooks / "commit-msg").read_text(encoding="utf-8"), upstream_cm_body)

            (wt / "README.md").write_text("adjacent test\n", encoding="utf-8")
            git(wt, "add", "README.md")
            git(wt, "commit", "-q", "-m", "commit with adjacent helpers")
            self.assertEqual(
                log.read_text(encoding="utf-8").splitlines(),
                ["helper-loaded", "policy-ok", "post-main", "post-prev"],
            )


class PrepushTreeSemanticsTests(unittest.TestCase):
    def make_synthetic_repo(self, td):
        base = Path(td)
        remote = base / "remote.git"
        repo = base / "repo"
        git(base, "init", "--bare", "-q", str(remote))
        git(base, "init", "-q", "-b", "main", str(repo))
        git(repo, "remote", "add", "origin", str(remote))

        for rel in (".github/actions/ci-inputs/inputs.sh", ".config/rust-checks.sh", ".githooks/pre-push", "scripts/prepush"):
            dst = repo / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / rel, dst)

        (repo / ".github/ci-inputs").mkdir(parents=True, exist_ok=True)
        (repo / ".github/ci-inputs/not-rust.txt").write_text(
            "# non-rust inputs\ndocs\nwrangler/wrangler.toml\n",
            encoding="utf-8",
        )
        (repo / "docs").mkdir(parents=True, exist_ok=True)
        (repo / "docs/README.md").write_text("docs v1\n", encoding="utf-8")
        (repo / "wrangler").mkdir(parents=True, exist_ok=True)
        (repo / "wrangler/wrangler.toml").write_text("name = 'demo'\n", encoding="utf-8")
        (repo / "src").mkdir(parents=True, exist_ok=True)
        (repo / "src/lib.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
        (repo / "src/stable.rs").write_text("pub fn stable() {}\n", encoding="utf-8")
        (repo / "Cargo.toml").write_text("[package]\nname = \"demo\"\nversion = \"0.1.0\"\n", encoding="utf-8")

        git(repo, "add", "--all")
        git(repo, "commit", "-q", "-m", "initial")
        git(repo, "push", "-q", "-u", "origin", "main")
        return repo, remote

    def make_stub_bin(self, td, script_body):
        bin_dir = Path(td) / "stub-bin"
        bin_dir.mkdir(exist_ok=True)
        write_exec(bin_dir / "cargo", script_body)
        return bin_dir

    def set_machine_memory(self, repo, gib):
        """Make this repository's copy of the check see a machine with this much memory."""
        meminfo = repo.parent / "meminfo"
        meminfo.write_text(f"MemTotal: {gib * 1024 * 1024} kB\n", encoding="utf-8")
        script = repo / ".config/rust-checks.sh"
        text = script.read_text(encoding="utf-8")
        self.assertIn("/proc/meminfo", text)
        script.write_text(text.replace("/proc/meminfo", str(meminfo)), encoding="utf-8")

    def make_fake_boat(self, td, bin_dir):
        """Install a `boat` that runs each remote command here, with /home/user inside td."""
        home = Path(td) / "boat-home"
        home.mkdir()
        write_exec(
            bin_dir / "boat",
            f"""#!/usr/bin/env bash
set -euo pipefail
shift 2
cwd=.
while [ "$#" -gt 1 ]; do
  case "$1" in
    --cwd) cwd="${{2/\\/home\\/user/{home}}}" ;;
  esac
  shift 2
done
cd "$cwd"
exec bash -c "${{1//\\/home\\/user/{home}}}"
""",
        )
        return home

    def test_prepush_skips_non_rust_prunes_not_rust_merges_base_and_preserves_mtimes(self):
        with tempfile.TemporaryDirectory() as td:
            repo, remote = self.make_synthetic_repo(td)
            invocations = Path(td) / "cargo.log"
            fake_cargo = f"""#!/usr/bin/env bash
set -euo pipefail
if [ "${{1:-}}" = "metadata" ]; then
  printf '{{"packages":[{{"name":"demo"}}]}}\\n'
  exit 0
fi
printf '%s | cwd=%s | has_wrangler=%s | has_main_change=%s\\n' \\
  "$*" "$PWD" \\
  "$(test -f wrangler/wrangler.toml && echo yes || echo no)" \\
  "$(test -f src/from_main.rs && echo yes || echo no)" >> {invocations}
if grep -q 'NEEDS_WRANGLER' src/lib.rs 2>/dev/null && [ ! -f wrangler/wrangler.toml ]; then
  echo "error: couldn't read wrangler/wrangler.toml" >&2
  exit 101
fi
if grep -q 'USE_DELETED_MAIN_FN' src/lib.rs 2>/dev/null && grep -q 'DELETED_ON_MAIN' src/from_main.rs 2>/dev/null; then
  echo "error[E0433]: symbol removed on main" >&2
  exit 101
fi
"""
            bin_dir = self.make_stub_bin(td, fake_cargo)
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
            git(repo, "config", "core.hooksPath", ".githooks", env=env)

            git(repo, "checkout", "-q", "-b", "docs/only", "main", env=env)
            (repo / "docs/README.md").write_text("docs v2\n", encoding="utf-8")
            git(repo, "add", "docs/README.md", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "docs only", env=env)
            git(repo, "push", "-q", "origin", "docs/only", env=env)
            self.assertFalse(invocations.exists())

            git(repo, "push", "-q", "origin", ":docs/only", env=env)
            self.assertFalse(invocations.exists())

            git(repo, "checkout", "-q", "-b", "feat/pruned", "main", env=env)
            git(repo, "checkout", "-q", "main", env=env)
            (repo / "src/from_main.rs").write_text("// DELETED_ON_MAIN\n", encoding="utf-8")
            git(repo, "add", "src/from_main.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "main change", env=env)
            git(repo, "push", "-q", "--no-verify", "origin", "main", env=env)

            git(repo, "checkout", "-q", "feat/pruned", env=env)
            (repo / "src/lib.rs").write_text("// NEEDS_WRANGLER\n", encoding="utf-8")
            git(repo, "add", "src/lib.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "read wrangler", env=env)
            res = git(repo, "push", "origin", "feat/pruned", env=env, check=False)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("couldn't read wrangler/wrangler.toml", res.stderr)
            self.assertEqual(git(remote, "branch", "--list", "feat/pruned").stdout.strip(), "")
            self.assertTrue((repo / "wrangler/wrangler.toml").is_file())
            log_text = invocations.read_text(encoding="utf-8")
            self.assertIn("has_wrangler=no", log_text)
            self.assertIn("has_main_change=yes", log_text)

            stable_in_tree = repo / "target/prepush/tree/src/stable.rs"
            self.assertTrue(stable_in_tree.is_file())
            mtime_before = stable_in_tree.stat().st_mtime_ns
            time.sleep(0.05)

            (repo / ".github/ci-inputs/not-rust.txt").write_text("# non-rust inputs\ndocs\n", encoding="utf-8")
            git(repo, "add", ".github/ci-inputs/not-rust.txt", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "keep wrangler.toml", env=env)
            invocations.write_text("", encoding="utf-8")
            git(repo, "push", "-q", "origin", "feat/pruned", env=env)
            self.assertIn("has_wrangler=yes", invocations.read_text(encoding="utf-8"))
            self.assertEqual(stable_in_tree.stat().st_mtime_ns, mtime_before)

            (repo / "src/lib.rs").write_text("// USE_DELETED_MAIN_FN\n", encoding="utf-8")
            git(repo, "add", "src/lib.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "stale call", env=env)
            res2 = git(repo, "push", "origin", "feat/pruned", env=env, check=False)
            self.assertNotEqual(res2.returncode, 0)
            self.assertIn("symbol removed on main", res2.stderr)

            git(repo, "checkout", "-q", "main", env=env)
            (repo / "src/stable.rs").write_text("pub fn stable_main() {}\n", encoding="utf-8")
            git(repo, "add", "src/stable.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "conflict on main", env=env)
            git(repo, "push", "-q", "--no-verify", "origin", "main", env=env)

            git(repo, "checkout", "-q", "feat/pruned", env=env)
            (repo / "src/stable.rs").write_text("pub fn stable_branch() {}\n", encoding="utf-8")
            git(repo, "add", "src/stable.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "conflict on branch", env=env)
            invocations.write_text("", encoding="utf-8")
            res3 = git(repo, "push", "origin", "feat/pruned", env=env, check=False)
            self.assertNotEqual(res3.returncode, 0)
            self.assertIn("conflicts with base", res3.stderr)
            self.assertEqual(invocations.read_text(encoding="utf-8"), "")

    def test_prepush_fails_closed_when_git_diff_tree_fails(self):
        with tempfile.TemporaryDirectory() as td:
            repo, _ = self.make_synthetic_repo(td)
            real_git = shutil.which("git")
            bin_dir = self.make_stub_bin(td, "#!/usr/bin/env bash\nexit 0\n")
            write_exec(
                bin_dir / "git",
                f"""#!/usr/bin/env bash
for arg in "$@"; do
  if [ "$arg" = "diff-tree" ]; then
    echo "fatal: simulated diff-tree failure" >&2
    exit 128
  fi
done
exec {real_git} "$@"
""",
            )
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
            git(repo, "checkout", "-q", "-b", "feat/diff-tree-fail", "main", env=env)
            (repo / "src/lib.rs").write_text("pub fn changed() {}\n", encoding="utf-8")
            git(repo, "add", "src/lib.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "rust change", env=env)

            res = subprocess.run(
                ["bash", ".config/rust-checks.sh", "prepush", "--commit", "HEAD", "--base", "main"],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("failed to classify changed CI inputs", res.stderr)

    def test_prepush_fails_closed_on_invalid_not_rust_pathspec(self):
        with tempfile.TemporaryDirectory() as td:
            repo, remote = self.make_synthetic_repo(td)
            bin_dir = self.make_stub_bin(td, "#!/usr/bin/env bash\nexit 0\n")
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
            git(repo, "config", "core.hooksPath", ".githooks", env=env)

            git(repo, "checkout", "-q", "-b", "feat/bad-pathspec", "main", env=env)
            (repo / ".github/ci-inputs/not-rust.txt").write_text(":(invalid-magic)docs\n", encoding="utf-8")
            git(repo, "add", ".github/ci-inputs/not-rust.txt", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "invalid pathspec", env=env)

            res = git(repo, "push", "origin", "feat/bad-pathspec", env=env, check=False)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("failed to classify changed CI inputs", res.stderr)
            self.assertEqual(git(remote, "branch", "--list", "feat/bad-pathspec").stdout.strip(), "")

    def test_prepush_interactive_tty_checks_head_without_hanging(self):
        with tempfile.TemporaryDirectory() as td:
            repo, _ = self.make_synthetic_repo(td)
            invocations = Path(td) / "tty-cargo.log"
            bin_dir = self.make_stub_bin(
                td,
                f"""#!/usr/bin/env bash
if [ "${{1:-}}" = "metadata" ]; then
  printf '{{"packages":[{{"name":"demo"}}]}}\\n'
  exit 0
fi
printf '%s\\n' "$*" >> {invocations}
""",
            )
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
            git(repo, "checkout", "-q", "-b", "feat/tty", "main", env=env)
            (repo / "src/lib.rs").write_text("pub fn tty_test() {}\n", encoding="utf-8")
            git(repo, "add", "src/lib.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "tty change", env=env)

            master, slave = pty.openpty()
            try:
                proc = subprocess.run(
                    ["bash", ".config/rust-checks.sh", "prepush"],
                    cwd=repo,
                    env=env,
                    stdin=slave,
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
            finally:
                os.close(master)
                os.close(slave)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue(invocations.is_file())
            self.assertIn("clippy", invocations.read_text(encoding="utf-8"))

    def test_prepush_by_hand_without_a_terminal_fails_when_it_checked_nothing(self):
        with tempfile.TemporaryDirectory() as td:
            repo, _ = self.make_synthetic_repo(td)
            for command in (
                ["scripts/prepush"],
                ["scripts/prepush", "origin"],
                ["scripts/prepush", "--base", "main"],
                ["scripts/prepush", "origin", "--base", "main"],
            ):
                with self.subTest(command=command):
                    proc = subprocess.run(
                        command,
                        cwd=repo,
                        env=clean_git_env(),
                        stdin=subprocess.DEVNULL,
                        capture_output=True,
                        text=True,
                        timeout=30,
                    )
                    self.assertEqual(proc.returncode, 2, proc.stderr)
                    self.assertIn("Nothing was checked", proc.stderr)

            for command in (["--commit", "HEAD", "--base", "HEAD"], ["--base", "HEAD", "--commit", "HEAD"]):
                with self.subTest(command=command):
                    proc = subprocess.run(
                        ["scripts/prepush", *command],
                        cwd=repo,
                        env=clean_git_env(),
                        stdin=subprocess.DEVNULL,
                        capture_output=True,
                        text=True,
                        timeout=30,
                    )
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertIn("touches only non-Rust CI inputs", proc.stderr)

            write_exec(repo / "legacy-hooks/pre-push", "#!/bin/sh\nscripts/prepush --push\n")
            for hooks in (".githooks", "legacy-hooks"):
                with self.subTest(up_to_date_push_through=hooks):
                    git(repo, "config", "core.hooksPath", hooks)
                    self.assertIn("Everything up-to-date", git(repo, "push", "origin", "main").stderr)

    def test_parallel_lanes_retries_sequentially_on_single_slot_exit_75(self):
        with tempfile.TemporaryDirectory() as td:
            repo, _ = self.make_synthetic_repo(td)
            self.set_machine_memory(repo, 64)
            slot_lock = Path(td) / "slot.lock"
            runs_log = Path(td) / "slot-runs.log"
            bin_dir = self.make_stub_bin(
                td,
                f"""#!/usr/bin/env bash
set -euo pipefail
if [ "${{1:-}}" = "--version" ]; then
  echo "cargo 1.100.0"
  exit 0
fi
if [ "${{1:-}}" = "metadata" ]; then
  printf '{{"packages":[{{"name":"demo"}}]}}\\n'
  exit 0
fi
if [ "${{1:-}}" = "fmt" ]; then
  exit 0
fi
exec 8>"{slot_lock}"
if ! flock -n 8; then
  echo "Local build capacity reserved. Use Boat for this build." >&2
  exit 75
fi
sleep 0.2
printf '%s\\n' "$1" >> "{runs_log}"
""",
            )
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
            (repo / "target/clippy/build").mkdir(parents=True, exist_ok=True)
            (repo / "target/check/build").mkdir(parents=True, exist_ok=True)
            proc = subprocess.run(
                ["bash", ".config/rust-checks.sh", "all"],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            ran = runs_log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(ran.count("clippy"), 2, ran)
            self.assertEqual(ran.count("check"), 1, ran)
            self.assertEqual(ran.count("doc"), 1, ran)

    def test_prepush_fails_closed_with_boat_hint_on_exit_75(self):
        with tempfile.TemporaryDirectory() as td:
            repo, remote = self.make_synthetic_repo(td)
            bin_dir = self.make_stub_bin(
                td,
                """#!/usr/bin/env bash
if [ "${1:-}" = "--version" ]; then
  echo "cargo 1.100.0"
  exit 0
fi
if [ "${1:-}" = "metadata" ]; then
  printf '{"packages":[{"name":"demo"}]}\\n'
  exit 0
fi
if [ "${1:-}" = "fmt" ]; then
  exit 0
fi
echo "Local build capacity reserved. Use Boat for this build." >&2
exit 75
""",
            )
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
            git(repo, "config", "core.hooksPath", ".githooks", env=env)
            git(repo, "checkout", "-q", "-b", "feat/exit-75", "main", env=env)
            (repo / "src/lib.rs").write_text("pub fn reserved() {}\n", encoding="utf-8")
            git(repo, "add", "src/lib.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "rust edit", env=env)

            res = git(repo, "push", "origin", "feat/exit-75", env=env, check=False)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("TWO_BOT_PREPUSH_BOAT_ID", res.stderr)
            self.assertEqual(git(remote, "branch", "--list", "feat/exit-75").stdout.strip(), "")

    def test_prepush_boat_offload_syncs_pruned_tree_preserves_mtimes_and_refuses_on_failure(self):
        with tempfile.TemporaryDirectory() as td:
            repo, remote = self.make_synthetic_repo(td)
            fake_boat_home = Path(td) / "boat-home"
            fake_boat_home.mkdir()
            boat_log = Path(td) / "boat.log"
            bin_dir = self.make_stub_bin(
                td,
                f"""#!/usr/bin/env bash
set -euo pipefail
if [ "${{1:-}}" = "metadata" ]; then
  printf '{{"packages":[{{"name":"demo"}}]}}\\n'
  exit 0
fi
printf 'cargo:%s|wrangler=%s\\n' "$1" "$(test -f wrangler/wrangler.toml && echo yes || echo no)" >> "{boat_log}"
if grep -q 'FAIL_ON_BOAT' src/lib.rs 2>/dev/null; then
  echo "error: failed on boat" >&2
  exit 101
fi
""",
            )
            write_exec(
                bin_dir / "boat",
                f"""#!/usr/bin/env bash
set -euo pipefail
sub="$1"
id="$2"
shift 2
[ "$id" = "bx_test" ]
if [ "$sub" = "ssh" ]; then
  cmd="${{1//\\/home\\/user/{fake_boat_home}}}"
  exec bash -c "$cmd"
elif [ "$sub" = "exec" ]; then
  cwd=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --timeout) shift 2 ;;
      --cwd) cwd="${{2/\\/home\\/user/{fake_boat_home}}}"; shift 2 ;;
      *) break ;;
    esac
  done
  cmd="${{1//\\/home\\/user/{fake_boat_home}}}"
  cd "$cwd"
  exec bash -c "$cmd"
fi
exit 2
""",
            )
            env = clean_git_env({
                "PATH": f"{bin_dir}:{os.environ['PATH']}",
                "TWO_BOT_PREPUSH_BOAT_ID": "bx_test",
            })
            git(repo, "config", "core.hooksPath", ".githooks", env=env)

            git(repo, "checkout", "-q", "-b", "feat/boat", "main", env=env)
            (repo / "src/lib.rs").write_text("// FAIL_ON_BOAT\n", encoding="utf-8")
            git(repo, "add", "src/lib.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "broken on boat", env=env)
            failed = git(repo, "push", "origin", "feat/boat", env=env, check=False)
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("failed on boat", failed.stderr)
            self.assertEqual(git(remote, "branch", "--list", "feat/boat").stdout.strip(), "")
            self.assertIn("wrangler=no", boat_log.read_text(encoding="utf-8"))

            synced_stable = next(fake_boat_home.glob("two-bot-prepush/*/tree/src/stable.rs"))
            mtime_before = synced_stable.stat().st_mtime_ns
            time.sleep(0.05)

            (repo / "src/lib.rs").write_text("pub fn fixed_on_boat() {}\n", encoding="utf-8")
            git(repo, "add", "src/lib.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "fixed on boat", env=env)
            git(repo, "push", "-q", "origin", "feat/boat", env=env)
            self.assertEqual(synced_stable.stat().st_mtime_ns, mtime_before)
            self.assertIn("feat/boat", git(remote, "branch", "--list", "feat/boat").stdout)

    def test_sequential_exit_75_retry_propagates_first_command_failure(self):
        with tempfile.TemporaryDirectory() as td:
            repo, _ = self.make_synthetic_repo(td)
            self.set_machine_memory(repo, 64)
            slot_lock = Path(td) / "slot.lock"
            retried_cmd = Path(td) / "retried.txt"
            second_ran = Path(td) / "second.log"
            bin_dir = self.make_stub_bin(
                td,
                f"""#!/usr/bin/env bash
set -euo pipefail
if [ "${{1:-}}" = "--version" ]; then
  echo "cargo 1.100.0"
  exit 0
fi
if [ "${{1:-}}" = "metadata" ]; then
  printf '{{"packages":[{{"name":"demo"}}]}}\\n'
  exit 0
fi
if [ "${{1:-}}" = "fmt" ]; then
  exit 0
fi
exec 8>"{slot_lock}"
if ! flock -n 8; then
  printf '%s\\n' "$1" > "{retried_cmd}"
  exit 75
fi
sleep 0.15
if [ -f "{retried_cmd}" ]; then
  target="$(cat "{retried_cmd}")"
  if [ "$1" = "$target" ] && {{ [ "$1" = "check" ] || [[ " $* " == *" --workspace "* ]]; }}; then
    echo "error: retried first command failed" >&2
    exit 101
  fi
  if [ "$target" = "clippy" ] && [ "$1" = "clippy" ] && [[ " $* " == *" -p two-bot-core "* ]]; then
    echo "ran-second" >> "{second_ran}"
  fi
  if [ "$target" = "check" ] && [ "$1" = "doc" ]; then
    echo "ran-second" >> "{second_ran}"
  fi
fi
""",
            )
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
            (repo / "target/clippy/build").mkdir(parents=True, exist_ok=True)
            (repo / "target/check/build").mkdir(parents=True, exist_ok=True)
            proc = subprocess.run(
                ["bash", ".config/rust-checks.sh", "all"],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(proc.returncode, 101, proc.stderr)
            self.assertIn("retried first command failed", proc.stderr)
            self.assertFalse(second_ran.exists())

    def test_prepush_boat_offload_refuses_on_sync_failure_and_handles_type_transitions(self):
        with tempfile.TemporaryDirectory() as td:
            repo, remote = self.make_synthetic_repo(td)
            fake_boat_home = Path(td) / "boat-home"
            fake_boat_home.mkdir()
            exec_log = Path(td) / "boat-exec.log"
            bin_dir = self.make_stub_bin(
                td,
                """#!/usr/bin/env bash
if [ "${1:-}" = "metadata" ]; then
  printf '{"packages":[{"name":"demo"}]}\\n'
  exit 0
fi
exit 0
""",
            )
            write_exec(
                bin_dir / "boat",
                f"""#!/usr/bin/env bash
set -euo pipefail
sub="$1"
id="$2"
shift 2
[ "$id" = "bx_test" ]
if [ "$sub" = "ssh" ]; then
  if [ "${{FAIL_BOAT_SSH:-0}}" = "1" ]; then
    echo "ssh sync failed" >&2
    exit 255
  fi
  cmd="${{1//\\/home\\/user/{fake_boat_home}}}"
  exec bash -c "$cmd"
elif [ "$sub" = "exec" ]; then
  echo "exec-ran" >> "{exec_log}"
  cwd=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --timeout) shift 2 ;;
      --cwd) cwd="${{2/\\/home\\/user/{fake_boat_home}}}"; shift 2 ;;
      *) break ;;
    esac
  done
  cmd="${{1//\\/home\\/user/{fake_boat_home}}}"
  cd "$cwd"
  exec bash -c "$cmd"
fi
exit 2
""",
            )
            env = clean_git_env({
                "PATH": f"{bin_dir}:{os.environ['PATH']}",
                "TWO_BOT_PREPUSH_BOAT_ID": "bx_test",
            })
            git(repo, "config", "core.hooksPath", ".githooks", env=env)
            git(repo, "checkout", "-q", "-b", "feat/boat-types", "main", env=env)

            (repo / "src/a").mkdir()
            (repo / "src/a/file.txt").write_text("in dir\n", encoding="utf-8")
            (repo / "src/b").write_text("plain file\n", encoding="utf-8")
            os.symlink("stable.rs", repo / "src/c")
            (repo / "src/delete_me.rs").write_text("pub fn bye() {}\n", encoding="utf-8")
            git(repo, "add", "--all", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "setup types", env=env)
            git(repo, "push", "-q", "origin", "feat/boat-types", env=env)

            remote_tree = next(fake_boat_home.glob("two-bot-prepush/*/tree"))
            self.assertTrue((remote_tree / "src/a/file.txt").is_file())
            self.assertTrue((remote_tree / "src/b").is_file())
            self.assertTrue((remote_tree / "src/c").is_symlink())
            self.assertTrue((remote_tree / "src/delete_me.rs").is_file())

            shutil.rmtree(repo / "src/a")
            os.symlink("stable.rs", repo / "src/a")
            (repo / "src/b").unlink()
            (repo / "src/b").mkdir()
            (repo / "src/b/nested.txt").write_text("now dir\n", encoding="utf-8")
            (repo / "src/c").unlink()
            (repo / "src/c").write_text("now file\n", encoding="utf-8")
            (repo / "src/delete_me.rs").unlink()
            git(repo, "add", "--all", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "flip types", env=env)
            git(repo, "push", "-q", "origin", "feat/boat-types", env=env)

            self.assertTrue((remote_tree / "src/a").is_symlink())
            self.assertEqual(os.readlink(remote_tree / "src/a"), "stable.rs")
            self.assertTrue((remote_tree / "src/b/nested.txt").is_file())
            self.assertFalse((remote_tree / "src/c").is_symlink())
            self.assertEqual((remote_tree / "src/c").read_text(encoding="utf-8"), "now file\n")
            self.assertEqual((remote_tree / "src/stable.rs").read_text(encoding="utf-8"), "pub fn stable() {}\n")
            self.assertFalse((remote_tree / "src/delete_me.rs").exists())

            exec_log.write_text("", encoding="utf-8")
            (repo / "src/lib.rs").write_text("pub fn never_synced() {}\n", encoding="utf-8")
            git(repo, "add", "src/lib.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "ssh fails", env=env)
            failed = git(repo, "push", "origin", "feat/boat-types", env={**env, "FAIL_BOAT_SSH": "1"}, check=False)
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("ssh sync failed", failed.stderr)
            self.assertEqual(exec_log.read_text(encoding="utf-8"), "")
            self.assertNotEqual(
                git(remote, "rev-parse", "refs/heads/feat/boat-types").stdout.strip(),
                git(repo, "rev-parse", "HEAD").stdout.strip(),
            )

    def test_parallel_lanes_initializes_toolchain_once_before_lanes_and_propagates_failure(self):
        with tempfile.TemporaryDirectory() as td:
            repo, _ = self.make_synthetic_repo(td)
            marker = Path(td) / "toolchain.ready"
            calls = Path(td) / "calls.log"
            bin_dir = self.make_stub_bin(
                td,
                f"""#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$1" >> "{calls}"
if [ "${{1:-}}" = "--version" ]; then
  if [ "${{SIMULATE_TOOLCHAIN_FAIL:-0}}" = "1" ]; then
    echo "error: rustup toolchain install failed" >&2
    exit 42
  fi
  sleep 0.15
  printf 'ready\\n' > "{marker}"
  echo "cargo 1.100.0"
  exit 0
fi
if [ ! -f "{marker}" ]; then
  echo "error: concurrent download race before toolchain init" >&2
  exit 1
fi
if [ "${{1:-}}" = "metadata" ]; then
  printf '{{"packages":[{{"name":"demo"}}]}}\\n'
  exit 0
fi
exit 0
""",
            )
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
            (repo / "target/clippy/build").mkdir(parents=True, exist_ok=True)
            (repo / "target/check/build").mkdir(parents=True, exist_ok=True)

            failed = subprocess.run(
                ["bash", ".config/rust-checks.sh", "all"],
                cwd=repo,
                env={**env, "SIMULATE_TOOLCHAIN_FAIL": "1"},
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(failed.returncode, 42)
            self.assertIn("rustup toolchain install failed", failed.stderr)
            self.assertEqual(calls.read_text(encoding="utf-8").splitlines(), ["--version"])

            calls.write_text("", encoding="utf-8")
            failed_fmt = subprocess.run(
                ["bash", ".config/rust-checks.sh", "fmt"],
                cwd=repo,
                env={**env, "SIMULATE_TOOLCHAIN_FAIL": "1"},
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(failed_fmt.returncode, 42)
            self.assertIn("rustup toolchain install failed", failed_fmt.stderr)
            self.assertEqual(calls.read_text(encoding="utf-8").splitlines(), ["--version"])

            calls.write_text("", encoding="utf-8")
            passed = subprocess.run(
                ["bash", ".config/rust-checks.sh", "all"],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(passed.returncode, 0, passed.stderr)
            logged = calls.read_text(encoding="utf-8").splitlines()
            self.assertEqual(logged[0], "--version")
            self.assertEqual(logged.count("--version"), 1, logged)
            self.assertIn("clippy", logged)
            self.assertIn("check", logged)
            self.assertIn("doc", logged)

    def test_prepush_checks_stacked_branch_against_live_parent(self):
        for key, value in (
            ("t3-merge-base-ref", "refs/remotes/origin/feat/parent"),
            ("gh-merge-base", "feat/parent"),
        ):
            with self.subTest(config=key), tempfile.TemporaryDirectory() as td:
                repo, remote = self.make_synthetic_repo(td)
                bin_dir = self.make_stub_bin(
                    td,
                    """#!/usr/bin/env bash
if [ "${1:-}" = "metadata" ]; then
  printf '{"packages":[{"name":"demo"}]}\\n'
elif [ -e src/removed_api.rs ]; then
  echo "error[E0433]: removed on the live parent" >&2
  exit 101
fi
""",
                )
                env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
                git(repo, "push", "-q", "origin", "main:feat/parent")
                git(repo, "fetch", "-q", "origin")
                git(repo, "checkout", "-q", "-b", "feat/child")
                git(repo, "config", f"branch.feat/child.{key}", value)
                git(repo, "config", "core.hooksPath", ".githooks")
                (repo / "src/lib.rs").write_text("pub fn child() {}\n", encoding="utf-8")
                git(repo, "commit", "-q", "--no-verify", "-a", "-m", "child")

                other = Path(td) / "other"
                git(Path(td), "clone", "-q", "-b", "feat/parent", str(remote), str(other))
                (other / "src/removed_api.rs").write_text("// removed\n", encoding="utf-8")
                git(other, "add", "--all")
                git(other, "commit", "-q", "--no-verify", "-m", "advance parent")
                git(other, "push", "-q", "--no-verify", "origin", "feat/parent")

                refused = git(repo, "push", "origin", "feat/child", env=env, check=False)
                self.assertNotEqual(refused.returncode, 0)
                self.assertIn("removed on the live parent", refused.stderr)
                self.assertEqual(git(remote, "branch", "--list", "feat/child").stdout.strip(), "")

                offline = {**env, "TWO_BOT_PREPUSH_NO_FETCH": "1"}
                git(repo, "update-ref", "refs/remotes/origin/feat/parent", "main")
                git(repo, "push", "-q", "origin", "feat/child", env=offline)
                self.assertIn("feat/child", git(remote, "branch", "--list", "feat/child").stdout)

                git(remote, "update-ref", "-d", "refs/heads/feat/child")
                git(repo, "update-ref", "refs/remotes/origin/feat/parent", git(other, "rev-parse", "HEAD").stdout.strip())
                git(remote, "branch", "-D", "feat/parent")
                git(repo, "push", "-q", "origin", "feat/child", env=env)
                self.assertIn("feat/child", git(remote, "branch", "--list", "feat/child").stdout)
                self.assertEqual(git(repo, "for-each-ref", "refs/two-bot-prepush").stdout, "")

    def test_prepush_refuses_a_branch_that_moves_during_the_check(self):
        with tempfile.TemporaryDirectory() as td:
            repo, remote = self.make_synthetic_repo(td)
            git(repo, "config", "core.hooksPath", ".githooks")
            git(repo, "checkout", "-q", "-b", "feat/later")
            (repo / "src/lib.rs").write_text("pub fn later() {}\n", encoding="utf-8")
            git(repo, "commit", "-q", "--no-verify", "-a", "-m", "later")
            later = git(repo, "rev-parse", "HEAD").stdout.strip()
            git(repo, "branch", "feat/moves", "main")
            bin_dir = self.make_stub_bin(
                td,
                f"""#!/usr/bin/env bash
if [ "${{1:-}}" = "metadata" ]; then
  git --git-dir={repo}/.git update-ref refs/heads/feat/moves {later}
  printf '{{"packages":[{{"name":"demo"}}]}}\\n'
fi
""",
            )
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}", "TWO_BOT_BASE_REF": "none"})

            moved = git(repo, "push", "origin", "feat/moves", env=env, check=False)
            self.assertNotEqual(moved.returncode, 0, moved.stderr)
            self.assertEqual(git(remote, "branch", "--list", "feat/moves").stdout.strip(), "")

            git(repo, "push", "-q", "origin", "feat/moves", env=env)
            self.assertEqual(git(remote, "rev-parse", "feat/moves").stdout.strip(), later)

    def test_prepush_trial_merge_ignores_git_trace_output(self):
        with tempfile.TemporaryDirectory() as td:
            repo, _ = self.make_synthetic_repo(td)
            bin_dir = self.make_stub_bin(td, "#!/usr/bin/env bash\nprintf '{\"packages\":[{\"name\":\"demo\"}]}\\n'\n")
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}", "GIT_TRACE": "1"})
            git(repo, "checkout", "-q", "-b", "feat/child")
            (repo / "src/lib.rs").write_text("pub fn child() {}\n", encoding="utf-8")
            git(repo, "commit", "-q", "-a", "-m", "child")
            git(repo, "checkout", "-q", "main")
            (repo / "src/stable.rs").write_text("pub fn moved() {}\n", encoding="utf-8")
            git(repo, "commit", "-q", "-a", "-m", "advance main")
            res = subprocess.run(
                ["bash", ".config/rust-checks.sh", "prepush", "--commit", "feat/child", "--base", "main"],
                cwd=repo, env=env, capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("moved", (repo / "target/prepush/tree/src/stable.rs").read_text(encoding="utf-8"))

    def test_prepush_rejects_invalid_explicit_base_and_env_base_while_preserving_none(self):
        with tempfile.TemporaryDirectory() as td:
            repo, remote = self.make_synthetic_repo(td)
            cargo_log = Path(td) / "cargo-base.log"
            bin_dir = self.make_stub_bin(
                td,
                f"""#!/usr/bin/env bash
if [ "${{1:-}}" = "metadata" ]; then
  printf '{{"packages":[{{"name":"demo"}}]}}\\n'
  exit 0
fi
printf '%s\\n' "$*" >> "{cargo_log}"
exit 0
""",
            )
            env = clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"})
            git(repo, "config", "core.hooksPath", ".githooks", env=env)

            git(repo, "checkout", "-q", "-b", "feat/bad-base", "main", env=env)
            (repo / "src/lib.rs").write_text("pub fn valid() {}\n", encoding="utf-8")
            git(repo, "add", "src/lib.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "valid rust edit", env=env)

            bad_cli = subprocess.run(
                ["bash", ".config/rust-checks.sh", "prepush", "--commit", "HEAD", "--base", "mian"],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertNotEqual(bad_cli.returncode, 0)
            self.assertIn("invalid --base revision: mian", bad_cli.stderr)
            self.assertFalse(cargo_log.exists())

            bad_push = git(
                repo,
                "push",
                "origin",
                "feat/bad-base",
                env={**env, "TWO_BOT_BASE_REF": "mian"},
                check=False,
            )
            self.assertNotEqual(bad_push.returncode, 0)
            self.assertIn("invalid TWO_BOT_BASE_REF revision: mian", bad_push.stderr)
            self.assertEqual(git(remote, "branch", "--list", "feat/bad-base").stdout.strip(), "")
            self.assertFalse(cargo_log.exists())

            ok_cli = subprocess.run(
                ["bash", ".config/rust-checks.sh", "prepush", "--commit", "HEAD", "--base", "none"],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(ok_cli.returncode, 0, ok_cli.stderr)
            self.assertTrue(cargo_log.exists())

            cargo_log.unlink()
            ok_push = git(
                repo,
                "push",
                "origin",
                "feat/bad-base",
                env={**env, "TWO_BOT_BASE_REF": "none"},
                check=False,
            )
            self.assertEqual(ok_push.returncode, 0, ok_push.stderr)
            self.assertIn("feat/bad-base", git(remote, "branch", "--list", "feat/bad-base").stdout)
            self.assertTrue(cargo_log.exists())

    def test_boat_offload_decodes_ndjson_error_frames_into_readable_stderr(self):
        with tempfile.TemporaryDirectory() as td:
            repo, remote = self.make_synthetic_repo(td)
            fake_boat_home = Path(td) / "boat-home"
            fake_boat_home.mkdir()
            bin_dir = self.make_stub_bin(td, "#!/usr/bin/env bash\nexit 0\n")
            write_exec(
                bin_dir / "boat",
                f"""#!/usr/bin/env bash
set -euo pipefail
sub="$1"
id="$2"
shift 2
[ "$id" = "bx_json" ]
if [ "$sub" = "ssh" ]; then
  cmd="${{1//\\/home\\/user/{fake_boat_home}}}"
  exec bash -c "$cmd"
elif [ "$sub" = "exec" ]; then
  printf '%s\\n' '{{"processId":1,"stderrOffset":0,"stdoutOffset":0,"type":"attached"}}'
  printf '%s\\n' '{{"data":"error[E0433]: cannot find foo\\n  --> src/lib.rs:1:1\\n","nextOffset":52,"type":"stderr"}}'
  printf '%s\\n' '{{"exitCode":101,"signal":null,"status":"exited","stderrOffset":52,"stdoutOffset":0,"type":"exit"}}'
  exit 101
fi
exit 2
""",
            )
            env = clean_git_env({
                "PATH": f"{bin_dir}:{os.environ['PATH']}",
                "TWO_BOT_PREPUSH_BOAT_ID": "bx_json",
            })
            git(repo, "config", "core.hooksPath", ".githooks", env=env)
            git(repo, "checkout", "-q", "-b", "feat/boat-json", "main", env=env)
            (repo / "src/lib.rs").write_text("pub fn broken() {}\n", encoding="utf-8")
            git(repo, "add", "src/lib.rs", env=env)
            git(repo, "commit", "-q", "--no-verify", "-m", "trigger boat ndjson error", env=env)

            res = git(repo, "push", "origin", "feat/boat-json", env=env, check=False)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("error[E0433]: cannot find foo\n  --> src/lib.rs:1:1", res.stderr)
            self.assertNotIn('"type":"attached"', res.stderr)
            self.assertNotIn('"type":"stderr"', res.stderr)
            self.assertEqual(git(remote, "branch", "--list", "feat/boat-json").stdout.strip(), "")

    def test_small_machine_checks_one_lane_at_a_time_with_warm_targets(self):
        for gib, together in ((8, False), (64, True)):
            with self.subTest(gib=gib), tempfile.TemporaryDirectory() as td:
                repo, _ = self.make_synthetic_repo(td)
                self.set_machine_memory(repo, gib)
                log = Path(td) / "lanes.log"
                # The first step of each lane waits for the other lane's first step.
                bin_dir = self.make_stub_bin(
                    td,
                    f"""#!/usr/bin/env bash
case "$1" in --version|metadata|fmt) exit 0 ;; esac
lane="$(basename "$CARGO_TARGET_DIR")"
echo "$lane $1" >> "{log}"
case "$*" in
  "clippy --workspace "*) other=check ;;
  "check "*) other=clippy ;;
  *) exit 0 ;;
esac
touch "{td}/$lane.running"
for _ in $(seq {200 if together else 10}); do
  if [ -e "{td}/$other.running" ]; then
    echo together >> "{log}"
    sleep 0.3
    break
  fi
  sleep 0.1
done
rm "{td}/$lane.running"
""",
                )
                for lane in ("clippy", "check"):
                    (repo / f"target/{lane}/build").mkdir(parents=True)
                proc = subprocess.run(
                    ["bash", ".config/rust-checks.sh", "all"],
                    cwd=repo,
                    env=clean_git_env({"PATH": f"{bin_dir}:{os.environ['PATH']}"}),
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                ran = log.read_text(encoding="utf-8").splitlines()
                self.assertEqual("together" in ran, together, ran)
                steps = [step for step in ran if step != "together"]
                expected = ["clippy clippy", "clippy clippy", "check check", "check doc"]
                self.assertEqual(sorted(steps), sorted(expected))
                if not together:
                    self.assertEqual(steps, expected)

    def test_push_refused_after_a_killed_compiler_blames_memory_last(self):
        killed = (
            "A compiler was killed (signal 9): the machine probably ran out of memory. The code may be fine."
        )
        with tempfile.TemporaryDirectory() as td:
            repo, remote = self.make_synthetic_repo(td)
            bin_dir = self.make_stub_bin(
                td,
                r"""#!/usr/bin/env bash
case "$1" in --version|metadata|fmt) exit 0 ;; esac
if [ "$1" = "${KILLED:-}" ]; then
  printf 'error: could not compile `demo` (bin "demo" test)\n\nCaused by:\n' >&2
  printf "  process didn't exit successfully: \`rustc %030000d\` (signal: 9, SIGKILL: kill)\n" 0 >&2
  exit 101
fi
if [ "$1" = "${BROKEN:-}" ]; then
  printf 'error[E0061]: this function takes 1 argument\n' >&2
  printf "3 |   process didn't exit successfully: (signal: 9, SIGKILL: kill)\n" >&2
  exit 101
fi
""",
            )
            self.make_fake_boat(td, bin_dir)
            base_env = {"PATH": f"{bin_dir}:{os.environ['PATH']}"}
            env = clean_git_env(base_env)
            git(repo, "config", "core.hooksPath", ".githooks", env=env)
            boat = {"TWO_BOT_PREPUSH_BOAT_ID": "bx_test"}
            for gib, stub, memory_blamed in (
                (8, {"KILLED": "clippy"}, True),
                (8, {"KILLED": "check"}, True),
                (8, {"KILLED": "doc"}, True),
                (8, {"KILLED": "check", **boat}, True),
                (64, {"KILLED": "clippy"}, True),
                (64, {"KILLED": "check"}, True),
                (64, {"KILLED": "check", "BROKEN": "clippy"}, True),
                (8, {"BROKEN": "clippy"}, False),
                (64, {"BROKEN": "doc"}, False),
            ):
                with self.subTest(gib=gib, **stub):
                    git(repo, "checkout", "-q", "-B", "feat/killed", "main", env=env)
                    self.set_machine_memory(repo, gib)
                    git(repo, "commit", "-q", "--no-verify", "-am", "rust input", env=env)
                    res = git(
                        repo, "push", "origin", "feat/killed", env=clean_git_env({**base_env, **stub}), check=False
                    )
                    self.assertNotEqual(res.returncode, 0)
                    self.assertEqual(git(remote, "branch", "--list", "feat/killed").stdout.strip(), "")
                    self.assertIn("Push refused: shared Rust checks failed", res.stderr)
                    hook_output = res.stderr.split("error: failed to push some refs")[0].rstrip()
                    if memory_blamed:
                        self.assertEqual(hook_output.splitlines()[-1], killed)
                    else:
                        self.assertNotIn(killed, hook_output)

    def test_boat_offload_copies_hard_linked_files_and_refuses_other_file_types(self):
        with tempfile.TemporaryDirectory() as td:
            repo, remote = self.make_synthetic_repo(td)
            bin_dir = self.make_stub_bin(td, "#!/usr/bin/env bash\nexit 0\n")
            boat_home = self.make_fake_boat(td, bin_dir)
            env = clean_git_env({
                "PATH": f"{bin_dir}:{os.environ['PATH']}",
                "TWO_BOT_PREPUSH_BOAT_ID": "bx_test",
            })
            git(repo, "config", "core.hooksPath", ".githooks", env=env)
            git(repo, "checkout", "-q", "-b", "feat/links", "main", env=env)

            def push(content):
                (repo / "src/lib.rs").write_text(content, encoding="utf-8")
                git(repo, "add", "src", env=env)
                git(repo, "commit", "-q", "--no-verify", "-m", "rust edit", env=env)
                return git(repo, "push", "origin", "feat/links", env=env, check=False)

            for name in ("one.sh", "two.sh"):
                write_exec(repo / "src" / name, "same content\n")
            first = push("pub fn a() {}\n")
            self.assertEqual(first.returncode, 0, first.stderr)

            # Another program can replace equal files in the local tree with hard links.
            local = repo / "target/prepush/tree/src"
            (local / "two.sh").unlink()
            os.link(local / "one.sh", local / "two.sh")
            linked = push("pub fn b() {}\n")
            self.assertEqual(linked.returncode, 0, linked.stderr)
            self.assertTrue(os.path.samefile(local / "one.sh", local / "two.sh"))
            copied = next(boat_home.glob("two-bot-prepush/*/tree/src"))
            for name in ("one.sh", "two.sh"):
                self.assertTrue((copied / name).is_file(), name)
                self.assertEqual((copied / name).read_text(encoding="utf-8"), "same content\n")
                self.assertTrue((copied / name).stat().st_mode & stat.S_IXUSR, name)
            self.assertEqual((copied / "lib.rs").read_text(encoding="utf-8"), "pub fn b() {}\n")

            os.mkfifo(local / "pipe")
            refused = push("pub fn c() {}\n")
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("cannot copy ./src/pipe to Boat", refused.stderr)
            self.assertNotEqual(
                git(remote, "rev-parse", "refs/heads/feat/links").stdout, git(repo, "rev-parse", "HEAD").stdout
            )


if __name__ == "__main__":
    unittest.main()
