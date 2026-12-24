#!/usr/bin/env python3
"""List production Rust items that no shipped program can reach.

rustc's dead_code lint stops at `pub`: a public item in a library counts as
used even when nothing calls it. This script copies the workspace, joins every
library, binary and kept example into one throwaway binary crate, and runs
`cargo check` on that. Inside one binary `pub` no longer hides anything, so the
compiler itself reports every item that cannot be reached from a `main`.

Test code is not compiled, so an item that only tests call is reported too.

usage: dead_code.py REPO WORKDIR [--out FILE]
"""
import argparse
import io
import json
import os
import re
import shutil
import subprocess
import tarfile
import tomllib
from pathlib import Path

# Library name in Rust -> crate folder.
LIBS = {
    "two_bot_core": "core",
    "two_bot_discord": "discord",
    "two_bot_store": "store",
    "two_bot_cutover": "cutover",
    "two_bot": "bot",
    "music_core": "music-core",
    "two_bot_music_audio": "music-audio",
    "music_nntune": "music-nntune",
    "music_worker_dave": "music-worker-dave",
    "two_bot_voice_probe": "voice-probe",
    "music_worker": "music-worker",
}
FOLDER_TO_LIB = {folder: lib for lib, folder in LIBS.items()}
# A main.rs with its own modules gets its own copy of the source folder. A file
# that the library and main.rs both declare is then compiled once in each copy,
# and an item in it counts as dead only when both copies report it.
BIN_COPY = "src_bin"


def export(repo, work):
    archive = subprocess.run(["git", "-C", repo, "archive", "HEAD"], check=True, capture_output=True).stdout
    with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
        tar.extractall(work, filter="data")


def roots(work):
    """Every shipped binary and every example, as (module name, folder, file)."""
    found = []
    for folder in LIBS.values():
        base = work / "crates" / folder
        if (base / "src/main.rs").is_file():
            shutil.copytree(base / "src", base / BIN_COPY)
        files = [base / BIN_COPY / "main.rs", *sorted((base / "src/bin").glob("*.rs")), *sorted((base / "examples").glob("*.rs"))]
        for file in files:
            if file.is_file():
                name = "root_" + re.sub(r"\W", "_", f"{folder}_{file.stem}")
                found.append((name, folder, file))
    return found


def rewrite(path, own_module, work):
    text = original = path.read_text()
    text = re.sub(r"\bcrate::", f"crate::{own_module}::", text)
    text = re.sub(r"\bcrate as\b", f"crate::{own_module} as", text)
    for lib in LIBS:
        text = re.sub(rf"(?<![\w:]){lib}::", f"crate::{lib}::", text)
        text = re.sub(rf"(?<![\w:])::{lib}::", f"crate::{lib}::", text)
        text = re.sub(rf"\buse {lib}( as|;)", rf"use crate::{lib}\1", text)
    # Report what the source currently silences.
    text = re.sub(r"#\[(allow|expect)\(dead_code\)\]", "", text)
    text = re.sub(r"#\[cfg_attr\([^\n]*?, allow\(dead_code\)\)\]", "", text)
    text = re.sub(r'migrate!\("\./migrations"\)', lambda _: f'migrate!("../{path.relative_to(work / "crates").parts[0]}/migrations")', text)
    if text != original:
        path.write_text(text)


def toml_value(value):
    if isinstance(value, bool):
        return str(value).lower()
    if isinstance(value, list):
        return "[" + ", ".join(toml_value(v) for v in value) + "]"
    if isinstance(value, dict):
        return "{ " + ", ".join(f"{k} = {toml_value(v)}" for k, v in value.items()) + " }"
    return json.dumps(value)


def manifest(work):
    root = tomllib.loads((work / "Cargo.toml").read_text())
    shared, merged = root["workspace"]["dependencies"], {}
    for folder in LIBS.values():
        crate = tomllib.loads((work / "crates" / folder / "Cargo.toml").read_text())
        tables = [crate.get("dependencies", {}), crate.get("dev-dependencies", {})]
        tables += [t.get("dependencies", {}) for t in crate.get("target", {}).values()]
        for table in tables:
            for name, spec in table.items():
                if name.replace("-", "_") in LIBS:
                    continue
                spec = {"version": spec} if isinstance(spec, str) else dict(spec)
                spec.pop("optional", None)
                if spec.pop("workspace", False):
                    base = shared[name]
                    base = {"version": base} if isinstance(base, str) else dict(base)
                    spec = {**base, "features": base.get("features", []) + spec.get("features", [])}
                if "path" in spec:
                    spec["path"] = "../" + Path(spec["path"]).name
                old = merged.get(name, {})
                spec["features"] = sorted(set(old.get("features", []) + spec.get("features", [])))
                merged[name] = {**old, **spec}
    lines = ["[package]", 'name = "mono"', 'version = "0.4.0"', 'edition = "2021"', "[features]", 'default = ["db"]',
             "db = []", "db-tests = []", "test-support = []", "fixture = []", "[dependencies]"]
    lines += [f"{name} = {toml_value(spec)}" for name, spec in sorted(merged.items())]
    text = (work / "Cargo.toml").read_text()
    text = re.sub(r"(?m)^members = .*$", 'members = ["crates/mono", "crates/sqlx", "crates/testsupport"]', text)
    text = re.sub(r"(?m)^(default-members|exclude) = .*\n", "", text)
    (work / "Cargo.toml").write_text(text)
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("repo")
    parser.add_argument("work", type=Path)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    work = args.work.resolve()
    if any((work / name).exists() for name in ("crates", "Cargo.toml")):
        raise SystemExit(f"{work} already holds a build; pass an empty folder")
    work.mkdir(parents=True, exist_ok=True)
    export(args.repo, work)

    mono = work / "crates/mono"
    (mono / "src").mkdir(parents=True)
    (mono / "Cargo.toml").write_text(manifest(work))
    entries = roots(work)
    main_files = {file: name for name, _, file in entries}
    for folder in LIBS.values():
        base = work / "crates" / folder
        for top in ("src", "examples", "tests", BIN_COPY):  # examples include files from tests
            owner = main_files.get(base / BIN_COPY / "main.rs") if top == BIN_COPY else FOLDER_TO_LIB[folder]
            for file in (base / top).rglob("*.rs"):
                rewrite(file, main_files.get(file) or owner, work)

    # The control proves the lint is on: the run fails unless it is reported.
    lines = ['#![recursion_limit = "512"]', "mod control { pub mod inner { pub fn planted_dead_item() {} } }"]
    for lib, folder in LIBS.items():
        lines.append(f'#[path = "../../{folder}/src/lib.rs"]\nmod {lib};')
    for name, _, file in entries:
        text = file.read_text()
        text = re.sub(r"(?m)^(async )?fn main\(", r"pub \1fn main(", text)
        file.write_text(text)
        lines.append(f'#[path = "{os.path.relpath(file, mono / "src")}"]\nmod {name};')
    lines.append("fn main() {")
    lines += [f"    let _ = {name}::main();" for name, _, _ in entries]
    lines.append("}")
    (mono / "src/main.rs").write_text("\n".join(lines) + "\n")

    run = subprocess.run(["cargo", "check", "-p", "mono", "--message-format=json"],
                         cwd=work, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=False,
                         env={**os.environ, "CARGO_TARGET_DIR": str(work / "target"), "CARGO_BUILD_BUILD_DIR": str(work / "target")})
    dead, errors = {}, []
    for line in run.stdout.splitlines():
        message = json.loads(line).get("message")
        if not isinstance(message, dict):
            continue
        if message["level"] == "error":
            errors.append(message["rendered"])
        if (message.get("code") or {}).get("code") != "dead_code":
            continue
        for span in message["spans"]:
            if span["is_primary"]:
                copy = os.path.relpath((work / span["file_name"]).resolve(), work)
                key = (copy.replace(f"/{BIN_COPY}/", "/src/"), span["line_start"], span["column_start"])
                name = span["text"][0]["text"][span["column_start"] - 1:span["column_end"] - 1]
                dead.setdefault(key, {"name": name, "message": message["message"], "copies": set()})["copies"].add(copy)
    if errors:
        print("\n".join(errors[:40]))
        raise SystemExit(f"{len(errors)} errors: the joined crate does not compile")
    if run.returncode != 0:
        raise SystemExit(f"cargo check failed (exit {run.returncode}): {run.stderr.strip()}")
    compiled = set()
    for dep_info in (work / "target").rglob("mono-*.d"):
        for file in re.findall(r"\S+\.rs(?=\s|:|$)", dep_info.read_text()):
            compiled.add(os.path.relpath((work / file).resolve(), work))
    items = []
    for (file, line, column), item in sorted(dead.items()):
        copies = {file, file.replace("/src/", f"/{BIN_COPY}/")} & compiled
        if item["copies"] == copies:
            items.append({"file": file, "line": line, "column": column, "name": item["name"], "message": item["message"]})
    if not any(item["name"] == "planted_dead_item" for item in items):
        raise SystemExit("the planted dead item was not reported, so this result proves nothing")
    dead = [item for item in items if item["name"] != "planted_dead_item"]
    text = json.dumps(dead, indent=1) + "\n"
    if args.out:
        args.out.write_text(text)
    print(f"{len(dead)} unreachable items in {len({d['file'] for d in dead})} files")


if __name__ == "__main__":
    main()
