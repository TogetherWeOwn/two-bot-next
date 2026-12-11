#!/usr/bin/env python3
import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]

_DEPS_SPEC = importlib.util.spec_from_file_location(
    "docker_dependency_layer", Path(__file__).with_name("test-docker-deps.py"))
_deps = importlib.util.module_from_spec(_DEPS_SPEC)
_DEPS_SPEC.loader.exec_module(_deps)
Refusal = _deps.Refusal
require = _deps.require
_copy_parts = _deps._copy_parts


SUBPROCESS_TIMEOUT_SECONDS = 30


class MetadataFetchError(ValueError):
    """The locked cargo-metadata probe failed, timed out or never spawned."""

def _expected_sources(root):
    manifest = tomllib.loads((root / "Cargo.toml").read_text())
    return frozenset({
        "Cargo.toml",
        "Cargo.lock",
        *(f"{member}/Cargo.toml" for member in manifest["workspace"]["members"]),
    })


EXPECTED_SOURCES = _expected_sources(ROOT)


def _layer_instructions(docker_text):
    from_seen = False
    workdir_seen = False
    layer_started = False
    instructions = []
    for line in docker_text.replace("\\\n", " ").splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if stripped.startswith("COPY . ."):
            break
        upper = stripped.split()[0].upper()
        if upper == "COPY":
            require(stripped.startswith("COPY "),
                    f"dependency layer must use uppercase COPY: {stripped}")
            require(from_seen and workdir_seen,
                    f"dependency-layer COPY before the builder preamble: {stripped}")
            layer_started = True
            instructions.append(("copy", stripped))
        elif upper == "RUN":
            require(stripped.startswith("RUN "),
                    f"dependency layer must use uppercase RUN: {stripped}")
            require(from_seen and workdir_seen,
                    f"dependency-layer RUN before the builder preamble: {stripped}")
            layer_started = True
            instructions.append(("run", stripped))
        elif upper == "FROM":
            require(stripped.startswith("FROM "),
                    f"dependency layer must use uppercase FROM: {stripped}")
            require(not from_seen and not layer_started,
                    f"unexpected dependency-layer preamble: {stripped}")
            from_seen = True
            instructions.append(("preamble", stripped))
        elif upper == "WORKDIR":
            require(stripped == "WORKDIR /app",
                    "dependency-layer WORKDIR must be the pinned builder "
                    f"directory: {stripped}")
            require(from_seen and not workdir_seen and not layer_started,
                    f"unexpected dependency-layer preamble: {stripped}")
            workdir_seen = True
            instructions.append(("preamble", stripped))
        else:
            raise Refusal(
                f"unsupported dependency-layer instruction: {stripped}")
    return instructions


def dependency_sources(docker_text):
    sources = []
    for kind, stripped in _layer_instructions(docker_text):
        if kind != "copy":
            continue
        srcs, _destination = _copy_parts(stripped)
        sources.extend(srcs)
    return sources


def check_sources(sources, root=ROOT):
    expected = _expected_sources(root)
    missing = expected - set(sources)
    extra = set(sources) - expected
    require(not missing,
            f"dependency layer lost pinned inputs: {sorted(missing)}")
    require(not extra,
            f"dependency layer gained unpinned inputs: {sorted(extra)}")


def reconstruct(docker_text, root, dest):
    return _deps.replay_layer(_layer_instructions(docker_text), root, dest)


def validate_layer(dest):
    manifest = tomllib.loads((dest / "Cargo.toml").read_text())
    require((dest / "Cargo.lock").is_file(),
            "Cargo.lock missing from dependency layer")
    members = [".", *manifest["workspace"]["members"]]
    for member in members:
        package = dest / member
        require((package / "Cargo.toml").is_file(),
                f"Missing dependency-layer manifest: {member}")
        require((package / "src/lib.rs").is_file()
                or (package / "src/main.rs").is_file(),
                f"Missing dependency-layer target: {member}")
    return len(members)


def run_locked_fetch(dest):
    try:
        subprocess.run(
            ["cargo", "metadata", "--offline", "--locked", "--no-deps",
             "--format-version", "1", "--manifest-path", str(dest / "Cargo.toml")],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            timeout=SUBPROCESS_TIMEOUT_SECONDS,
        )
    except subprocess.TimeoutExpired as error:
        raise MetadataFetchError(
            f"metadata fetch timeout after {SUBPROCESS_TIMEOUT_SECONDS}s; "
            "next: re-run the check; if the stall repeats, inspect the "
            "cargo metadata invocation and runner load") from error
    except OSError as error:
        raise MetadataFetchError(
            f"metadata fetch spawn failed ({error}); "
            "next: re-run the check on a runner with cargo installed") from error
    except subprocess.CalledProcessError as error:
        raise MetadataFetchError(
            "metadata fetch failed with exit status "
            f"{error.returncode}; next: re-run the check; if it repeats, "
            "inspect the dependency-layer Cargo.toml files") from error


def check_tree(docker_text, root, scratch_dir=None, fetch=run_locked_fetch):
    sources = dependency_sources(docker_text)
    require(sources, "no dependency-layer COPY sources found")
    check_sources(sources, root)
    with tempfile.TemporaryDirectory(
            prefix="docker-manifests-", dir=scratch_dir) as directory:
        layer = Path(directory)
        fetch_checked = reconstruct(docker_text, root, layer)
        require(fetch_checked, "dependency fetch layer was not checked")
        validate_layer(layer)
        fetch(layer)


def main():
    scratch = os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR") \
        or os.environ.get("RUNNER_TEMP")
    require(scratch,
            "missing scratch directory: set PAPERCLIP_RUN_SCRATCH_DIR "
            "or RUNNER_TEMP to a writable temp directory")
    docker = (ROOT / "Dockerfile").read_text()
    try:
        check_tree(docker, ROOT, scratch_dir=scratch)
    except MetadataFetchError as error:
        print(f"docker-manifests: {error}", file=sys.stderr)
        return 1
    print("Docker dependency-layer manifests: PASS (offline, locked)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
