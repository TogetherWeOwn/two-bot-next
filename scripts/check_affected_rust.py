#!/usr/bin/env python3
"""Run pre-push Rust checks for packages affected by the current Git diff."""

import argparse
import importlib.util
import itertools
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
CHECK_TIMEOUT = 1800
PREPUSH_TIMEOUT = 150
REMOTE_CHECK_FAILED = 97


class BoatUnavailable(ValueError):
    """The offloader could not return a Rust check verdict."""

# These cross-package test inputs have no Cargo dependency edge.
SHARED_INPUTS = {
    "crates/bot/tests/fixtures/voice_guild.json": "two-bot-discord",
    "crates/cutover/migration-candidates/": "two-bot-core",
    "crates/cutover/migrations/": "two-bot-core",
    "crates/store/migrations/": "two-bot-core",
    "crates/store/sql/": "two-bot-core",
    "docs/observability-event-catalog.md": "two-bot",
    "docs/tickets.md": "two-bot",
    "sql/": "two-bot-core",
}
WORKSPACE_INPUTS = {"Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml",
                    "clippy.toml", ".clippy.toml", "rustfmt.toml", ".rustfmt.toml"}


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


def select_packages(root, paths, metadata, *, direct_only=False):
    members = set(metadata["workspace_members"])
    packages = {Path(p["manifest_path"]).parent: p for p in metadata["packages"] if p["id"] in members}
    nested = sorted((directory for directory in packages if directory != root),
                    key=lambda directory: len(directory.parts), reverse=True)
    root_inputs = {"src/", "tests/", "examples/", "benches/", "build.rs"}
    if root in packages:
        root_inputs.update(Path(target["src_path"]).relative_to(root).as_posix()
                           for target in packages[root]["targets"])

    # Reuse the Actions selector's list of Rust inputs outside the packages.
    spec = importlib.util.spec_from_file_location("job_inputs", SCRIPTS / "job-inputs.py")
    job_inputs = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(job_inputs)
    direct, unowned = set(), []
    for path in paths:
        shared = {name for entry, name in SHARED_INPUTS.items() if matches(path, entry)}
        direct.update(shared)
        directory = next((p for p in nested if (root / path).is_relative_to(p)), None)
        if directory is not None:
            direct.add(packages[directory]["name"])
        elif root in packages and any(matches(path, entry) for entry in root_inputs):
            direct.add(packages[root]["name"])
        elif not shared and (job_inputs.RUST in job_inputs.classify(path) or Path(path).suffix == ".rs"):
            unowned.append(path)

    if direct_only:
        return sorted(direct), unowned, len(packages)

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
    if {"two-bot", "two-bot-core"}.intersection(packages):
        checks.insert(0, ["python3", "scripts/generate_command_reference.py"])
    return fmt, checks


def run_offloaded(root, head, checks, *, prepush=False):
    if not BOAT_OFFLOAD.is_file():
        raise BoatUnavailable("the guarded Boat offloader is missing. Use GitHub Actions.")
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
        shell_checks = ('export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 '
                        'CARGO_TERM_QUIET=true; '
                        + " && ".join(shlex.join(check) for check in checks))
        timeout = PREPUSH_TIMEOUT if prepush else CHECK_TIMEOUT
        if prepush:
            # Distinguish an observed Cargo failure from a lost/refused Boat job.
            shell_checks = f"( {shell_checks} ) || exit {REMOTE_CHECK_FAILED}"
        # The guarded offloader passes --no-env to Boat unless --with-env is requested.
        command = [BOAT_OFFLOAD, "run", "--label", "two-bot-affected-rust", "--no-local-fallback",
                   "--push", source, "--cwd", source.name, "--timeout", str(timeout),
                   "--", "sh", "-c", shell_checks]
        result = subprocess.run(command, timeout=timeout + 120)
        if prepush and result.returncode in (1, 75, 124):
            raise BoatUnavailable(f"Boat did not return a Rust verdict (exit {result.returncode})")
        result.check_returncode()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", default="origin/main", help="compare against the merge base with this ref")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--plan", action="store_true", help="print the selected packages without running checks")
    mode.add_argument("--fmt-only", action="store_true", help="check formatting without compiling")
    mode.add_argument("--prepush", action="store_true", help="check and unit-test directly changed packages")
    args = parser.parse_args(argv)
    started = monotonic()
    try:
        root = Path(capture(["git", "rev-parse", "--show-toplevel"]).rstrip("\n"))
        head = capture(["git", "rev-parse", "HEAD"], root).strip()
        paths = changed_paths(root, args.base)
        workspace_change = any(path in WORKSPACE_INPUTS or path.startswith(".cargo/") for path in paths)
        if workspace_change and not args.prepush:
            print("Shared Cargo input changed. Actions handles verification. No local checks ran.")
            return 0
        if not paths:
            print("No changes to check.")
            return 0
        metadata = decode_json(capture(["cargo", "metadata", "--format-version", "1", "--offline",
                                         "--locked", "--no-deps"], root))
        packages, unowned, workspace_size = select_packages(root, paths, metadata, direct_only=args.prepush)
        if workspace_change:
            subprocess.run(["cargo", "fmt", "--all", "--", "--check"], cwd=root, check=True, timeout=60)
        if unowned:
            print(f"Actions handles {len(unowned)} Rust input(s) outside the package plan.", flush=True)
        if not packages:
            print("No directly changed workspace packages to compile." if args.prepush
                  else "No affected workspace packages. No local checks ran.")
            return 0
        print("Affected packages: " + ", ".join(packages), flush=True)
        fmt, checks = commands(packages)
        if args.plan:
            return 0
        print("Checking formatting", flush=True)
        subprocess.run(fmt, cwd=root, check=True, timeout=60)
        if args.fmt_only:
            return 0
        if len(packages) == workspace_size:
            print("All workspace packages are affected. Use Actions for workspace Clippy.")
            return 0
        if args.prepush:
            flags = list(itertools.chain.from_iterable(("-p", package) for package in packages))
            checks.append(["cargo", "test", *flags, "--lib", "--bins", "--locked"])
            binaries = {package["name"] for package in metadata["packages"]
                        if any("bin" in target["kind"] for target in package["targets"])}
            if binaries.intersection(packages):
                checks.append(["cargo", "build", *flags, "--bins", "--locked"])
        try:
            run_offloaded(root, head, checks, prepush=args.prepush)
        except BoatUnavailable as error:
            if not args.prepush:
                raise
            print(f"Pre-push: {error}. Required CI will compile and test this commit.", file=sys.stderr)
            return 0
        print("Scoped Rust checks passed." if args.prepush else "Scoped Clippy passed. Actions runs tests.")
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
