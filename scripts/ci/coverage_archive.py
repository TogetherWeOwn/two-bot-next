#!/usr/bin/env python3
"""Transfer a Cargo coverage build and replay Cargo's ordered libtest invocations."""

import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_legacy_json
sys.path.pop(0)

TARGET = Path("target/llvm-cov-target")
COMMANDS = Path("docs/generated/commands.md")
MANIFEST = "invocations.json"
BUILD_ARGS = ["--workspace", "--lib", "--bins", "--tests", "--features",
              "two-bot-core/db", "--locked", "--no-fail-fast", "--no-report"]
RUN_ENV = {"CARGO_LLVM_COV", "CARGO_MANIFEST_DIR", "CARGO_MANIFEST_PATH",
           "LD_LIBRARY_PATH", "LLVM_PROFILE_FILE", "OUT_DIR"}
MAX_BYTES = 48 * 1024**3


def identity():
    revision = subprocess.check_output(["git", "rev-parse", "HEAD", "HEAD^{tree}"],
                                       text=True).splitlines()
    if revision[0] != os.environ["GITHUB_SHA"]:
        raise ValueError("coverage archive checkout differs from the event SHA")
    return {"run": os.environ["GITHUB_RUN_ID"], "sha": revision[0], "tree": revision[1],
            "workspace": str(Path.cwd())}


def runtime_env(env):
    return {k: v for k, v in env.items() if k in RUN_ENV or k.startswith("CARGO_PKG_")}


def record(binary):
    with open(os.environ["COVERAGE_INVOCATIONS"], "a", encoding="utf-8") as out:
        print(json.dumps({"binary": binary, "cwd": str(Path.cwd()), "env": runtime_env(os.environ)}), file=out)


def pack(cov, archive):
    binding = identity()
    with tempfile.TemporaryDirectory(dir=archive.parent) as scratch:
        plan = Path(scratch, "plan.jsonl")
        # Add Cargo's JSON message flag only to llvm-cov's cargo test invocation.
        cargo = Path(scratch, "cargo")
        cargo.write_text("""#!/bin/sh
if [ "$1" = test ]; then
    set -- "$@" --message-format=json-render-diagnostics
fi
export CARGO="$COVERAGE_REAL_CARGO"
exec "$CARGO" "$@"
""")
        cargo.chmod(0o700)
        runner_var = f"CARGO_TARGET_{os.uname().machine.upper()}_UNKNOWN_LINUX_GNU_RUNNER"
        env = os.environ | {runner_var: f"python3 {Path(__file__).resolve()} record",
                            "COVERAGE_INVOCATIONS": str(plan), "CARGO": str(cargo),
                            "COVERAGE_REAL_CARGO": shutil.which("cargo") or "cargo"}
        messages = subprocess.check_output([cov, "llvm-cov", *BUILD_ARGS], env=env, text=True)
        artifacts = [obj for line in messages.splitlines() if (obj := decode_legacy_json(line))["reason"]
                     == "compiler-artifact"]
        tests = [decode_legacy_json(line) for line in plan.read_text().splitlines()]
    test_paths = {test["binary"] for test in tests}
    compiled_tests = {a["executable"] for a in artifacts if a["profile"]["test"] and a["executable"]}
    if not tests or len(test_paths) != len(tests) or test_paths != compiled_tests:
        raise ValueError("Cargo test invocations disagree with its compiled test inventory")
    # Include CARGO_BIN_EXE helpers and libraries in Cargo's loader paths.
    target = TARGET.resolve()
    files = {Path(a["executable"]) for a in artifacts if a["executable"]}
    files.update(Path(name) for a in artifacts for name in a["filenames"] if name.endswith(".so"))
    for test in tests:
        for directory in test["env"].get("LD_LIBRARY_PATH", "").split(os.pathsep):
            path = Path(directory)
            if path.is_relative_to(target):
                files.update(path.glob("*.so*"))
    with tarfile.open(archive, "w:gz", compresslevel=1, dereference=True) as tar:
        # Cargo 1.100 puts harnesses in build-unit out/ directories. Without
        # this marker llvm-cov mistakes them for build-script outputs.
        markers = {path.parent.parent / "fingerprint" for path in files if path.parent.name == "out"}
        for path in sorted(files | {marker for marker in markers if marker.is_dir()}):
            tar.add(path, path.relative_to(target), recursive=False)
        data = json.dumps({"binding": binding, "tests": tests, "commands": COMMANDS.read_text(encoding="utf-8")}).encode()
        entry = tarfile.TarInfo(MANIFEST)
        entry.size = len(data)
        tar.addfile(entry, io.BytesIO(data))
    digest = checksum(archive)
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        print(f"sha256={digest}", file=out)
    print(f"coverage archive {binding}: {len(tests)} harnesses, {archive.stat().st_size} bytes, sha256={digest}")


def checksum(archive):
    with archive.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def unpack(archive, digest):
    if checksum(archive) != digest:
        raise ValueError("coverage archive digest differs from the build job output")
    TARGET.mkdir(parents=True, exist_ok=False)
    with tarfile.open(archive, "r|gz") as tar:
        remaining = min(MAX_BYTES, shutil.disk_usage(TARGET).free - 2 * 1024**3)
        for item in tar:
            path = Path(item.name)
            dest = TARGET / path
            marker = item.isdir() and path.name == "fingerprint"
            remaining -= item.size
            if (not (item.type in (tarfile.REGTYPE, tarfile.AREGTYPE) or marker)
                    or path.is_absolute() or ".." in path.parts
                    or not (path == Path(MANIFEST) or path.parts[:1] == ("debug",))
                    or item.size < 0 or remaining < 0 or dest.exists()):
                raise ValueError(f"invalid coverage archive member {item.name!r}")
            if marker:
                dest.mkdir(parents=True)
                continue
            dest.parent.mkdir(parents=True, exist_ok=True)
            with tar.extractfile(item) as source, dest.open("xb") as out:
                shutil.copyfileobj(source, out)
            dest.chmod(0o755 if item.mode & 0o100 else 0o644)
    manifest = load_plan()
    for test in manifest["tests"]:
        binary, cwd = Path(test["binary"]).resolve(), Path(test["cwd"]).resolve()
        if (not binary.is_relative_to(TARGET.resolve()) or not binary.is_file()
                or not os.access(binary, os.X_OK) or not cwd.is_relative_to(Path.cwd())
                or not cwd.is_dir() or runtime_env(test["env"]) != test["env"]):
            raise ValueError("coverage archive contains an invalid test invocation")
    with COMMANDS.open("x", encoding="utf-8") as commands:
        commands.write(manifest["commands"])
    print(f"restored coverage archive {manifest['binding']}: {len(manifest['tests'])} harnesses, sha256={digest}")


def load_plan():
    manifest = decode_legacy_json((TARGET / MANIFEST).read_text())
    if manifest["binding"] != identity() or not manifest["tests"]:
        raise ValueError("coverage archive must match the same run, event tree and workspace path")
    return manifest


def replay(args):
    if args[:len(BUILD_ARGS) + 2] != ["llvm-cov", *BUILD_ARGS, "--"]:
        raise ValueError("archived sweep no longer matches the original Cargo build flags")
    runner = str(Path(__file__).with_name("coverage_partition.py").resolve())
    failed = False
    for test in load_plan()["tests"]:
        result = subprocess.run([sys.executable, runner, test["binary"], *args[len(BUILD_ARGS) + 2:]],
                                cwd=test["cwd"], env=os.environ | test["env"])
        failed |= result.returncode != 0
    return int(failed)


if __name__ == "__main__":
    mode, *args = sys.argv[1:]
    if mode == "record":
        record(*args)
    elif mode == "pack":
        pack(args[0], Path(args[1]))
    elif mode == "unpack":
        unpack(Path(args[0]), args[1])
    elif mode == "replay":
        sys.exit(replay(args))
    else:
        sys.exit(f"unknown coverage archive mode: {mode}")
