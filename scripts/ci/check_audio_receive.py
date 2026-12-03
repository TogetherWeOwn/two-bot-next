"""Enforce the audio-receive ban and inspect the send-only music-worker ELF."""

import argparse
from collections import defaultdict
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
from script_intake import decode_json
sys.path.pop(0)

DENYLIST = Path(__file__).with_name("audio-receive-denylist.toml")
RUST_PATHS = (
    "*.rs", "crates/**/*.rs", "src/**/*.rs", "tests/**/*.rs", "examples/**/*.rs", "benches/**/*.rs",
)
BLOCKED = (
    "Blocked: TWO Privacy Policy v12 promises TWO Bot never listens to, records or "
    "stores voice/audio in voice channels. Adding audio-receive code needs a Privacy "
    "& Legal review first."
)
WORKER = "music-worker"
DAVE_BINDINGS = "music-worker-dave"
MUSIC_MANIFESTS = {
    WORKER: "crates/music-worker/Cargo.toml",
    DAVE_BINDINGS: "crates/music-worker-dave/Cargo.toml",
    "two-bot-music-audio": "crates/music-audio/Cargo.toml",
}
PINS = {"opusic-sys": "0.7.9", "opusic-c": "1.6.1"}
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
DECODER = (
    r"\b(?:opus_(?:(?:custom|dred|multistream|projection)_)?decod\w*"
    r"|celt_decod\w*|silk_Decode\w*|silk_InitDecoder|silk_Get_Decoder_Size)\b"
)
MUSIC_RECEIVE = DECODER + r"|\bopusic_(?:c|sys)\s*::[^;]*\b(?:Decoder|decoder)\b"
DECRYPT_CALL = r"(?:\.|::)\s*decrypt\b"
FORBIDDEN_SYMBOL = re.compile(
    DECODER + r"|\bdaveDecryptor\w*\b"
    r"|\b(?:VoiceTick|VoicePacket|VoiceData|VoiceReceiver|OpusDecoder)\b"
    # Rust v0 demangles inherent methods as <crate[hash]::Type>::method.
    r"|\bdavey(?:\[[0-9a-f]+\])?::(?:\w+::)*DaveSession>?::decrypt\b"
)
# The worker may load a library at run time only through music-worker-dave:
# one loader call site in the ELF, and no shared object named besides the pinned
# libdave. A second call site could load a path chosen at run time.
LOADER_SYMBOL = re.compile(r"\b(?:__libc_dlopen_mode|dlopen|dlmopen)\b")
LOADER_REFERENCE = re.compile(r"<(?:__libc_dlopen_mode|dlopen|dlmopen)(?:@[\w.]+)?>")
# music-worker-dave's only production load is the pinned path. Its one other
# load site is the test fixture module, which compiles only with debug assertions.
PINNED_LOAD = re.compile(r"Api::load\(Path::new\(LIBDAVE\)\)")
ANY_LOAD = re.compile(r"Api::load\(")
# The pinned path, as the bindings declare it.
PINNED_CONSTANT = re.compile(r'^const LIBDAVE: &str = "/opt/dave/lib/libdave\.so";$', re.MULTILINE)
LOADER_SOURCE = re.compile(r"\b(?:libloading|dlopen|dlmopen|__libc_dlopen_mode)\b|\bLibrary::new\(")
LOADER_CRATE = "libloading"
# libdave also exports its decryptor. Naming it anywhere would let a symbol lookup reach it.
DAVE_DECRYPTOR = re.compile(r"daveDecryptor\w*")
# glibc's x86-64 loader, the only interpreter the worker image ships.
INTERPRETER = "/lib64/ld-linux-x86-64.so.2"
PINNED_LIBRARY = b"/opt/dave/lib/libdave.so"
# Rust string literals are not NUL-terminated, so a name may run into the next literal.
# `.sock` paths are sockets, not shared objects.
SHARED_OBJECT = re.compile(rb"[\w./+-]*\.so(?!ck)(?:\.\d+)*")
OPUS_LIBRARY = re.compile(r"(?:lib)?opus[\w.-]*\.so(?:\..*)?", re.IGNORECASE)
SYMBOL_ROW = re.compile(r"^[ \t]*\d+:[ \t]+(?:\S+[ \t]+){2}(\S+)[ \t]+(?:\S+[ \t]+){3}(.+)$", re.MULTILINE)
BUILD_TARGET = "x86_64-unknown-linux-gnu"


def load_toml(path: Path) -> dict:
    with path.open("rb") as file:
        return tomllib.load(file)


def workspace_packages(root: Path) -> dict:
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--locked", "--offline"],
        cwd=root, timeout=90,
    )
    workspace = decode_json(metadata)
    members = set(workspace["workspace_members"])
    packages = {p["name"]: p for p in workspace["packages"] if p["id"] in members}
    if not packages or {p["id"] for p in packages.values()} != members:
        raise ValueError("incomplete or ambiguous Cargo workspace metadata")
    return packages


def check_manifests(root: Path, workspace: dict) -> tuple[dict, list[str]]:
    approved = {}
    violations = []
    for name, package in workspace.items():
        manifest = Path(package["manifest_path"]).resolve().relative_to(root).as_posix()
        if manifest == MUSIC_MANIFESTS.get(name):
            approved[name] = package["version"]
        elif name == WORKER or manifest == MUSIC_MANIFESTS[WORKER]:
            violations.append(f"{manifest}: expected {WORKER} at {MUSIC_MANIFESTS[WORKER]}")
        for dependency in package["dependencies"]:
            dep = dependency["name"]
            if dep in PINS and (
                name not in approved or dependency["req"] != f"={PINS[dep]}"
                or dependency["source"] != CRATES_IO or dependency.get("path") is not None
            ):
                violations.append(f"{manifest}: {dep} requires an approved music crate and its crates.io pin ={PINS[dep]}")
    return approved, violations


def check_lock(packages: list, package_pattern: re.Pattern, approved: dict) -> list[str]:
    violations = []
    parents = defaultdict(list)
    exceptions = set()
    for package in packages:
        name = package["name"]
        if name in PINS and package["version"] == PINS[name] and package.get("source") == CRATES_IO:
            exceptions.add(name)
        elif name == DAVE_BINDINGS and approved.get(name) == package["version"] and "source" not in package:
            exceptions.add(name)
        elif package_pattern.fullmatch(name.lower().replace("_", "-")):
            violations.append(f"Cargo.lock: disallowed package {name!r}")
        for dependency in package.get("dependencies", []):
            # Cargo disambiguates duplicates with a version and possibly a source.
            parents[dependency.split(" ", 1)[0]].append(package)

    # Follow the reverse closure, including target-specific, dev and build edges.
    # A main-bot crate must not get a waived dependency through either music crate.
    pending = sorted(exceptions)
    for dependency in pending:
        for package in parents[dependency]:
            name = package["name"]
            if name == "opusic-c" and name in exceptions and dependency == "opusic-sys":
                continue  # The pinned upstream binding depends on the pinned sys crate.
            if (package.get("source") is not None or approved.get(name) != package["version"]
                    or (dependency == DAVE_BINDINGS and name != WORKER)):
                violations.append(f"Cargo.lock: {name!r} may not depend on {dependency!r}")
            elif name not in pending:
                pending.append(name)
    # Only the libdave bindings may link a runtime loader crate, under any alias.
    for package in parents[LOADER_CRATE]:
        if package["name"] != DAVE_BINDINGS or "source" in package:
            violations.append(f"Cargo.lock: {package['name']!r} may not depend on {LOADER_CRATE!r}")
    return violations


def requires(predicate: str, flag: str) -> bool:
    """Whether a `cfg` predicate is false whenever `flag` is: the flag itself,
    or an `all(...)` with the flag as one of its top-level terms."""
    predicate = predicate.replace(" ", "")
    if predicate == flag:
        return True
    if not (predicate.startswith("all(") and predicate.endswith(")")):
        return False
    terms, depth, term = [], 0, ""
    for char in predicate[4:-1]:
        depth += (char == "(") - (char == ")")
        if char == "," and depth == 0:
            terms.append(term)
            term = ""
        else:
            term += char
    return flag in [*terms, term]


def gated(root_source: str, module: str, flag: str) -> bool:
    """Whether every declaration of `module` is compiled only when `flag` holds."""
    declarations = re.findall(rf"((?:#\[[^\n]*\]\n)*)mod {module};", root_source)
    return bool(declarations) and all(
        any(requires(cfg, flag) for cfg in re.findall(r"#\[cfg\((.*)\)\]", attributes))
        for attributes in declarations
    )


def check(root: Path, workspace: dict) -> list[str]:
    denylist = load_toml(DENYLIST)
    packages = load_toml(root / "Cargo.lock")["package"]
    sources = {path.resolve() for pattern in RUST_PATHS for path in root.glob(pattern)}
    sources.update(Path(t["src_path"]).resolve() for p in workspace.values() for t in p["targets"])
    if not packages or not sources:
        raise ValueError("expected packages in Cargo.lock and workspace Rust files")

    approved, violations = check_manifests(root, workspace)
    if WORKER not in workspace and (root / MUSIC_MANIFESTS[WORKER]).exists():
        violations.append(f"{MUSIC_MANIFESTS[WORKER]}: {WORKER} must be a workspace member")
    if (WORKER in workspace) != any(p["name"] == WORKER and "source" not in p for p in packages):
        violations.append(f"Cargo.lock: workspace and lockfile disagree about {WORKER}")
    violations.extend(check_lock(packages, re.compile("|".join(denylist["packages"])), approved))
    music_dirs = tuple(root / Path(MUSIC_MANIFESTS[name]).parent for name in approved)
    dave_dir = root / Path(MUSIC_MANIFESTS[DAVE_BINDINGS]).parent
    dave_lib = dave_dir / "src/lib.rs"
    dave_root = dave_lib.read_text(encoding="utf-8") if dave_lib.is_file() else ""
    # Test-only modules the compiler leaves out of a release build.
    excluded = {dave_dir / "src/fixture.rs": gated(dave_root, "fixture", "debug_assertions"),
                dave_dir / "src/tests.rs": gated(dave_root, "tests", "test")}
    pinned_loads, constructors = 0, 0
    main_pattern = re.compile("|".join(denylist["rust"] + denylist["main_bot_rust"]))
    test_pattern = "|".join(denylist["rust"] + [MUSIC_RECEIVE])
    music_pattern = re.compile(f"{test_pattern}|{DECRYPT_CALL}")
    synthetic_test_pattern = re.compile(test_pattern)

    for path in sorted(sources):
        filename = path.relative_to(root).as_posix().encode("unicode_escape").decode("ascii")
        source = path.read_text(encoding="utf-8")
        pattern = music_pattern if any(path.is_relative_to(path_root) for path_root in music_dirs) else main_pattern
        if (WORKER in approved and path == root / "crates/music-worker/src/tests.rs"
                and source.startswith("#![cfg(test)]\n")):
            # The compiler excludes this entire module from the release, even if a caller imports it.
            pattern = synthetic_test_pattern
        match = pattern.search(source)
        if not match and path.is_relative_to(dave_dir):
            # One library constructor, and every load but the pinned one in the debug-only fixture.
            pinned = len(PINNED_LOAD.findall(source))
            unpinned = len(ANY_LOAD.findall(source)) - pinned
            if not excluded.get(path):
                pinned_loads += pinned
                constructors += source.count("Library::new(")
            if unpinned and not excluded.get(path):
                match = ANY_LOAD.search(source)
        elif not match:
            # Every other workspace source, including the worker's own dependencies.
            match = LOADER_SOURCE.search(source)
        if not match and DAVE_DECRYPTOR.search(source):
            match = DAVE_DECRYPTOR.search(source)
        if match:
            line = source.count("\n", 0, match.start()) + 1
            violations.append(f"{filename}:{line}: disallowed audio-receive marker")
    # Across the bindings' release sources: one constructor, reached by one pinned load.
    if (constructors or pinned_loads) and (constructors, pinned_loads) != (1, 1):
        violations.append(f"{DAVE_BINDINGS}: expected one library constructor and one pinned load, "
                          f"found {constructors} and {pinned_loads}")
    if pinned_loads and not PINNED_CONSTANT.search(dave_root):
        violations.append(f"{DAVE_BINDINGS}: LIBDAVE must be {PINNED_LIBRARY.decode()}")
    return violations


def check_binary(binary: Path) -> list[str]:
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise ValueError("music-worker artifact is missing or is not executable")
    elf = subprocess.run(
        ["readelf", "--wide", "--file-header", "--program-headers", "--syms", "--dynamic", "--demangle", str(binary.resolve())],
        check=True, capture_output=True, text=True, errors="replace", timeout=60,
        env={**os.environ, "LC_ALL": "C"},
    )
    if elf.stderr or not re.search(r"^\s*Type:\s+(?:EXEC|DYN)\b", elf.stdout, re.MULTILINE):
        raise ValueError("music-worker artifact must be a readable ELF executable")
    if not re.search(r"^\s*Entry point address:\s+0x[0-9a-f]*[1-9a-f][0-9a-f]*$", elf.stdout, re.MULTILINE):
        raise ValueError("music-worker ELF has no entry point")
    if not re.search(r"^Symbol table '\.symtab' contains [1-9]\d* entries:", elf.stdout, re.MULTILINE):
        raise ValueError("music-worker ELF must retain its full symbol table")

    violations = set()
    for kind, symbol in SYMBOL_ROW.findall(elf.stdout):
        match = FORBIDDEN_SYMBOL.search(symbol) if kind != "FILE" else None
        if match:
            violations.add(f"music-worker ELF: disallowed symbol {match[0]}")
    for tag in sorted(set(re.findall(r"\((AUDIT|DEPAUDIT|FILTER|AUXILIARY|RPATH|RUNPATH)\)", elf.stdout))):
        violations.add(f"music-worker ELF: disallowed dynamic tag {tag}")
    needed = re.findall(r"\(NEEDED\).*?\[([^\]]+)\]", elf.stdout)
    for library in needed:
        if OPUS_LIBRARY.fullmatch(Path(library).name):
            violations.add(f"music-worker ELF: disallowed dynamic library {library!r}")
    interpreter = re.findall(r"\[Requesting program interpreter: ([^\]]+)\]", elf.stdout)
    if any(path != INTERPRETER for path in interpreter):
        violations.add(f"music-worker ELF: unexpected program interpreter {interpreter}")
    content = binary.read_bytes()
    for name in sorted({name.decode() for name in re.findall(rb"daveDecryptor\w*", content)}):
        violations.add(f"music-worker ELF: names the libdave decryptor {name}")
    if any(LOADER_SYMBOL.search(symbol) for kind, symbol in SYMBOL_ROW.findall(elf.stdout) if kind != "FILE"):
        allowed = [PINNED_LIBRARY, *(name.encode() for name in needed + interpreter)]
        unpinned = sorted({name.decode("ascii", "replace") for name in SHARED_OBJECT.findall(content)
                           if (b"/" in name or b"lib" in name) and not name.endswith(tuple(allowed))})
        code = subprocess.run(["objdump", "--disassemble", "--no-show-raw-insn", str(binary.resolve())],
                              check=True, capture_output=True, text=True, errors="replace", timeout=300,
                              env={**os.environ, "LC_ALL": "C"}).stdout
        # Count references from code, not the loader's own PLT stub or its label.
        sites, section = 0, ""
        for line in code.splitlines():
            if line.startswith("Disassembly of section "):
                section = line.removeprefix("Disassembly of section ").rstrip(":")
            elif not section.startswith(".plt") and line.startswith(" ") and LOADER_REFERENCE.search(line):
                sites += 1
        if sites != 1:
            violations.add(f"music-worker ELF: expected one runtime loader call site, found {sites}")
        if PINNED_LIBRARY not in content or unpinned:
            violations.add(f"music-worker ELF: runtime loader may name only {PINNED_LIBRARY.decode()}, found {unpinned}")
    return sorted(violations)


def build_worker(root: Path, target_dir: Path) -> Path:
    target_dir = target_dir.resolve()
    subprocess.run(
        ["cargo", "build", "--locked", "--release", "--package", WORKER, "--bin", WORKER,
         "--target", BUILD_TARGET, "--target-dir", str(target_dir)],
        cwd=root, check=True, timeout=1800, env={**os.environ, "CARGO_PROFILE_RELEASE_STRIP": "none"},
    )
    return target_dir / BUILD_TARGET / "release" / WORKER


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT)
    artifact = parser.add_mutually_exclusive_group()
    artifact.add_argument("--build-music-worker", type=Path, metavar="TARGET_DIR")
    artifact.add_argument("--music-worker-binary", type=Path)
    args = parser.parse_args()
    root = args.root.resolve()
    try:
        workspace = workspace_packages(root)
        violations = check(root, workspace)
        has_binary = any("bin" in target["kind"] for target in workspace.get(WORKER, {}).get("targets", []))
        if args.music_worker_binary is not None and not has_binary:
            raise ValueError("a music-worker artifact requires the music-worker workspace package")
        if not violations and has_binary:
            binary = args.music_worker_binary
            if args.build_music_worker is not None:
                binary = build_worker(root, args.build_music_worker)
            if binary is None:
                raise ValueError("music-worker is present and must have a checked release artifact")
            violations.extend(check_binary(binary))
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"Audio-receive check failed to scan: {error}", file=sys.stderr)
        return 1
    if violations:
        print(BLOCKED, *violations, sep="\n", file=sys.stderr)
        return 1
    print("Audio-receive check passed (Cargo manifests, Cargo.lock and workspace Rust files).")
    status = "passed" if has_binary else ("skipped: no worker binary" if WORKER in workspace else "skipped: workspace package is absent")
    print(f"Music worker ELF check {status}.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
