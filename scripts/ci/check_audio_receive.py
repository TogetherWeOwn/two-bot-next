"""Enforce the audio-receive ban and inspect the send-only music-worker ELF."""

import argparse
from collections import defaultdict
import os
import re
import struct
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
    # The test fixture hook loads an unpinned library; even a forced debug release must not ship it.
    # Only the crate root: a nested `other::music_worker_dave::fixture` module is not the hook.
    r"|(?<![\w:])music_worker_dave(?:\[[0-9a-f]+\])?::fixture::"
)
# The worker may load a library at run time only through music-worker-dave:
# one loader call site in the ELF, and no shared object named besides the pinned
# libdave. A second call site could load a path chosen at run time.
LOADER_SYMBOL = re.compile(r"\b(?:__libc_dlopen_mode|dlopen|dlmopen)\b")
LOADER_REFERENCE = re.compile(r"<(?:__libc_dlopen_mode|dlopen|dlmopen)(?:@[\w.]+)?>")
# music-worker-dave's release sources open only the pinned path, through a path-free
# constructor. Other loads live only in files gated by their own inner test-only `cfg`.
RELEASE_LOADER = {
    # Exactly one constructor, and it takes the pinned constant.
    r"\bLibrary::new\b": 1, r"\bLibrary::new\(LIBDAVE\)": 1,
    # The constant's declaration and that one use: a shadowing binding adds a name.
    r"\bLIBDAVE\b": 2, r'^const LIBDAVE: &str = "/opt/dave/lib/libdave\.so";$': 1,
    # One import, unaliased, so no other name can reach the constructor.
    r"\blibloading\b": 1, r"^use libloading::Library;$": 1,
    # One symbol lookup, and its name is a literal from the audited export list.
    r"\.get\b": 1, r"\.get::<\$signature>\(\$symbol\)": 1, r"\$symbol:literal\b": 1,
}
# The send-only exports: every byte string in the release sources.
EXPORTS = frozenset("""
daveSetLogSinkCallback daveSessionCreate daveSessionDestroy daveSessionInit daveSessionAddRecognizedUser
daveSessionRemoveRecognizedUser daveSessionSetExternalSender daveSessionGetMarshalledKeyPackage
daveSessionProcessProposals daveSessionProcessCommit daveCommitResultIsFailed daveCommitResultIsIgnored
daveCommitResultDestroy daveSessionProcessWelcome daveWelcomeResultDestroy daveSessionGetKeyRatchet
daveKeyRatchetDestroy daveEncryptorCreate daveEncryptorDestroy daveEncryptorSetKeyRatchet
daveEncryptorSetPassthroughMode daveEncryptorAssignSsrcToCodec daveEncryptorGetMaxCiphertextByteSize
daveEncryptorEncrypt daveFree
""".split())
RELEASE_LOADER_BANNED = re.compile(
    r"\b(?:dlopen|dlmopen|__libc_dlopen_mode|dlsym|dlvsym)\b|\bos::(?:unix|windows)::Library\b"
    r"|\bLibrary::(?:open|this|get)\b|\bget_singlethreaded\b|=\s*Library\b"
)
TEST_ONLY_FILE = re.compile(r"\A(?://[^\n]*\n)*#!\[cfg\((?:test|debug_assertions)\)\]\n")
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
    release_loader = []
    profile = load_toml(root / "Cargo.toml").get("profile", {}).get("release", {})
    if any(p.get("debug-assertions") for p in (profile, *profile.get("package", {}).values())):
        violations.append("Cargo.toml: the release profile may not enable debug assertions")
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
            # A file's own inner `cfg` keeps it out of a release build, however it is included.
            if not TEST_ONLY_FILE.match(source):
                release_loader.append(source)
                match = RELEASE_LOADER_BANNED.search(source) or next(
                    (m for m in re.finditer(r'\bbr?#*"([^"]*)"', source) if m[1] not in EXPORTS), None)
        elif not match:
            # Every other workspace source, including the worker's own dependencies.
            match = LOADER_SOURCE.search(source)
        if not match and DAVE_DECRYPTOR.search(source):
            match = DAVE_DECRYPTOR.search(source)
        if match:
            line = source.count("\n", 0, match.start()) + 1
            violations.append(f"{filename}:{line}: disallowed audio-receive marker")
    # Across the bindings' release sources, the loader has exactly the audited shape.
    if any(re.search(r"\bLibrary\b|\blibloading\b", source) for source in release_loader):
        for rule, expected in RELEASE_LOADER.items():
            found = sum(len(re.findall(rule, source, re.MULTILINE)) for source in release_loader)
            if found != expected:
                violations.append(f"{DAVE_BINDINGS}: release loader expects {expected} of /{rule}/, found {found}")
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
    needed = re.findall(r"^\s+NEEDED\s+(.*)$", subprocess.run(
        ["objdump", "-p", str(binary.resolve())], check=True, capture_output=True, text=True,
        errors="replace", timeout=60, env={**os.environ, "LC_ALL": "C"}).stdout, re.MULTILINE)
    for library in needed:
        if OPUS_LIBRARY.fullmatch(Path(library).name) or "/" in library:
            violations.add(f"music-worker ELF: disallowed dynamic library {library!r}")
    content = binary.read_bytes()
    interpreter = program_interpreters(content)
    if interpreter != [INTERPRETER.encode()]:
        violations.add(f"music-worker ELF: unexpected program interpreter {interpreter}")
    for name in sorted({name.decode() for name in re.findall(rb"daveDecryptor\w*", content)}):
        violations.add(f"music-worker ELF: names the libdave decryptor {name}")
    if any(LOADER_SYMBOL.search(symbol) for kind, symbol in SYMBOL_ROW.findall(elf.stdout) if kind != "FILE"):
        allowed = [PINNED_LIBRARY, INTERPRETER.encode(), *(name.encode() for name in needed)]
        unpinned = sorted({name.decode("ascii", "replace") for name in SHARED_OBJECT.findall(content)
                           if not named(name, allowed)})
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


def program_interpreters(content: bytes) -> list[bytes]:
    """Every PT_INTERP path in an ELF64 little-endian file, read in full to its NUL."""
    if content[:6] != b"\x7fELF\x02\x01":
        raise ValueError("music-worker artifact must be a 64-bit little-endian ELF")
    offset, size, count = struct.unpack_from("<Q", content, 0x20)[0], *struct.unpack_from("<HH", content, 0x36)
    paths = []
    for index in range(count):
        kind, _, start, _, _, length = struct.unpack_from("<IIQQQQ", content, offset + index * size)
        if kind == 3:  # PT_INTERP
            path = content[start:start + length]
            paths.append(path[:-1] if path.endswith(b"\0") and b"\0" not in path[:-1] else path)
    return paths


def named(name: bytes, allowed: list[bytes]) -> bool:
    """A heuristic, as Rust literals run together: an allowed absolute path may follow other
    text without a path separator, but a bare name must match exactly (`xlibc.so.6` differs)."""
    return any(name == path or (path.startswith(b"/") and name.endswith(path) and b"/" not in name[:-len(path)])
               for path in allowed)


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
