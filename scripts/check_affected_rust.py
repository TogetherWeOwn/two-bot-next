#!/usr/bin/env python3
"""Run pre-push Rust checks for packages affected by the current Git diff."""

import argparse
import importlib.util
import itertools
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tarfile
import tempfile
from time import monotonic

from script_intake import decode_json

SCRIPTS = Path(__file__).resolve().parent
BOAT_OFFLOAD = Path("/home/ubuntu/t3-handoff/bin/t3-boat-offload")
CONTROLLER_POOL = Path("/paperclip/.cache/two-bot-next-bounded")
CHECK_TIMEOUT = 1800
MAX_TEST_PACKAGES = 4

# These cross-package test inputs have no Cargo dependency edge.
SHARED_INPUTS = {
    "crates/bot/tests/fixtures/voice_guild.json": "two-bot-discord",
    "crates/cutover/migration-candidates/": "two-bot-core",
    "crates/cutover/migrations/": "two-bot-core",
    "crates/store/sql/": "two-bot-core",
}
WORKSPACE_INPUTS = {"Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml",
                    "clippy.toml", ".clippy.toml", "rustfmt.toml", ".rustfmt.toml"}
DATABASE_TEST_PACKAGES = {"two-bot", "two-bot-core", "two-bot-cutover", "two-bot-discord", "two-bot-store"}
# check.yml runs these with dedicated database inputs outside its integration sweep.
CI_ONLY_DATABASE_TESTS = {
    "two-bot-core": "cli_write_failure_and_crash_never_publish_prune_or_upload_a_partial_dump",
    "two-bot-cutover": "seeded_aggregates_render_exactly_guild_scoped_and_read_only",
}


def capture(args, cwd=None):
    return subprocess.check_output(args, cwd=cwd, timeout=30, encoding="utf-8",
                                   errors="surrogateescape")


def changed_paths(root, base):
    # Resolve first so a malformed ref cannot be parsed as a Git option.
    ref = capture(["git", "rev-parse", "--verify", "--end-of-options", f"{base}^{{commit}}"], root).strip()
    ancestor = capture(["git", "merge-base", ref, "HEAD"], root).strip()
    tracked = capture(["git", "diff", "--name-only", "--no-renames", "--no-ext-diff",
                       "--no-textconv", "-z", ancestor, "--"], root)
    untracked = capture(["git", "ls-files", "--others", "--exclude-standard", "-z"], root)
    return sorted(set(tracked.split("\0") + untracked.split("\0")) - {""})


def matches(path, entry):
    return path.startswith(entry) if entry.endswith("/") else path == entry


def select_packages(root, paths, metadata):
    members = set(metadata["workspace_members"])
    packages = {Path(p["manifest_path"]).parent: p for p in metadata["packages"] if p["id"] in members}
    nested = sorted((directory for directory in packages if directory != root),
                    key=lambda directory: len(directory.parts), reverse=True)
    root_inputs = {"src/", "examples/", "benches/", "build.rs"}
    if root in packages:
        root_inputs.update(Path(target["src_path"]).relative_to(root).as_posix()
                           for target in packages[root]["targets"])

    # Reuse the Actions selector's list of Rust inputs outside the packages.
    spec = importlib.util.spec_from_file_location("job_inputs", SCRIPTS / "job-inputs.py")
    job_inputs = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(job_inputs)
    direct, unowned = set(), []
    for path in paths:
        directory = next((p for p in nested if (root / path).is_relative_to(p)), None)
        if directory is not None:
            direct.add(packages[directory]["name"])
        elif root in packages and any(matches(path, entry) for entry in root_inputs):
            direct.add(packages[root]["name"])
        elif job_inputs.RUST in job_inputs.classify(path) or Path(path).suffix == ".rs":
            unowned.append(path)
        direct.update(name for entry, name in SHARED_INPUTS.items() if matches(path, entry))

    # Normal and build dependency edges propagate. Dev dependencies add the
    # immediate package's tests without treating that package's library as changed.
    library_edges, test_edges = [], []
    for package in packages.values():
        for dependency in package["dependencies"]:
            source = packages.get(Path(dependency.get("path") or "."))
            if source is not None:
                edges = test_edges if dependency["kind"] == "dev" else library_edges
                edges.append((source["name"], package["name"]))

    affected = direct.copy()
    while True:
        dependents = {target for source, target in library_edges if source in affected}
        if dependents <= affected:
            break
        affected.update(dependents)
    test_users = {target for source, target in test_edges if source in affected}
    return sorted(affected | test_users), unowned, len(packages)


def commands(packages):
    flags = list(itertools.chain.from_iterable(("-p", package) for package in packages))
    fmt = ["cargo", "fmt", *flags, "--", "--check"]
    clippy = ["cargo", "clippy", *flags, "--locked", "--quiet", "--all-features", "--all-targets",
              "--", "-D", "warnings"]
    checks = [clippy]
    database_tests = False
    if len(packages) <= MAX_TEST_PACKAGES:
        tests = ["cargo", "test", *flags, "--locked", "--quiet"]
        if "two-bot-core" in packages:
            tests.extend(["--features", "two-bot-core/db"])
        tests.extend(["--", "--test-threads=1"])
        database_tests = bool(DATABASE_TEST_PACKAGES.intersection(packages))
        if database_tests:
            for package in packages:
                if package in CI_ONLY_DATABASE_TESTS:
                    tests.extend(["--skip", CI_ONLY_DATABASE_TESTS[package]])
            tests = ["python3", "scripts/local_testdb.py", "exec", "--", *tests]
        checks.append(tests)
    if {"two-bot", "two-bot-core"}.intersection(packages):
        checks.insert(0, ["python3", "scripts/generate_command_reference.py"])
    return fmt, checks, database_tests


def run_offloaded(root, head, checks, database_tests):
    dirty = capture(["git", "status", "--porcelain"], root)
    actual_head = capture(["git", "rev-parse", "HEAD"], root).strip()
    if dirty or actual_head != head:
        raise ValueError("commit the worktree before offloading, or use --fmt-only while editing")
    print(f"Offloading source at {head}", flush=True)
    with tempfile.TemporaryDirectory(prefix="affected-rust-") as temporary:
        source = Path(temporary) / "two-bot-next"
        source.mkdir()
        archive = Path(temporary) / "source.tar"
        subprocess.run(["git", "archive", "--output", archive, head], cwd=root, check=True, timeout=60)
        with tarfile.open(archive) as contents:
            contents.extractall(source, filter="data")
        subprocess.run(["gitleaks", "dir", "--redact", "--no-banner", "."], cwd=source,
                       check=True, timeout=60)
        shell_checks = ('export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 '
                        'CARGO_TERM_QUIET=true; '
                        + " && ".join(shlex.join(check) for check in checks))
        size = ["--type", "default"] if database_tests else []
        subprocess.run([BOAT_OFFLOAD, "run", "--label", "two-bot-affected-rust",
                        *size, "--no-local-fallback", "--push", source, "--cwd", source.name,
                        "--timeout", str(CHECK_TIMEOUT), "--", "sh", "-c", shell_checks],
                       check=True, timeout=CHECK_TIMEOUT + 120)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", default="origin/main", help="compare against the merge base with this ref")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--plan", action="store_true", help="print the selected packages without running checks")
    mode.add_argument("--fmt-only", action="store_true", help="check formatting without compiling")
    args = parser.parse_args(argv)
    started = monotonic()
    try:
        root = Path(capture(["git", "rev-parse", "--show-toplevel"]).rstrip("\n"))
        head = capture(["git", "rev-parse", "HEAD"], root).strip()
        paths = changed_paths(root, args.base)
        if any(path in WORKSPACE_INPUTS or path.startswith(".cargo/") for path in paths):
            print("Shared Cargo input changed. Actions handles verification. No local checks ran.")
            return 0
        if not paths:
            print("No changes to check.")
            return 0
        metadata = decode_json(capture(["cargo", "metadata", "--format-version", "1", "--offline",
                                         "--locked", "--no-deps"], root))
        packages, unowned, workspace_size = select_packages(root, paths, metadata)
        if unowned:
            print(f"Actions handles {len(unowned)} Rust input(s) outside the package plan.", flush=True)
        if not packages:
            print("No affected workspace packages.")
            return 0
        print("Affected packages: " + ", ".join(packages), flush=True)
        fmt, checks, database_tests = commands(packages)
        if args.plan:
            return 0
        print("Checking formatting", flush=True)
        subprocess.run(fmt, cwd=root, check=True, timeout=60)
        if args.fmt_only:
            return 0
        if len(packages) == workspace_size:
            print("All workspace packages are affected. Use Actions for Clippy and tests.")
            return 0
        if len(packages) > MAX_TEST_PACKAGES:
            print(f"Actions handles tests for selections over {MAX_TEST_PACKAGES} packages.", flush=True)
        if BOAT_OFFLOAD.is_file():
            run_offloaded(root, head, checks, database_tests)
        elif DATABASE_TEST_PACKAGES.intersection(packages) or CONTROLLER_POOL.exists():
            raise ValueError("these packages require the guarded Boat offloader or GitHub Actions")
        else:
            # Keep tests that use an optional database from inheriting a live URL.
            local_env = {key: value for key, value in os.environ.items()
                         if "DATABASE_URL" not in key and not key.startswith("PG")}
            local_env["CARGO_TERM_QUIET"] = "true"
            for check in checks:
                subprocess.run(check, cwd=root, env=local_env, check=True, timeout=CHECK_TIMEOUT)
        passed = "Scoped Clippy passed." if len(packages) > MAX_TEST_PACKAGES else "Scoped Clippy and tests passed."
        print(passed)
        return 0
    except subprocess.CalledProcessError as error:
        print(f"Affected Rust checks failed (exit {error.returncode}).", file=sys.stderr)
        return 1
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"Affected Rust checks failed: {error}", file=sys.stderr)
        return 1
    finally:
        print(f"Affected Rust checks wall time: {monotonic() - started:.2f}s", flush=True)


if __name__ == "__main__":
    raise SystemExit(main())
