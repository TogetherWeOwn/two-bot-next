#!/usr/bin/env python3
"""Scan a pinned public PR from a separately operated, credential-free runner."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tempfile
import time

from script_intake import decode_json


REPOSITORY = "TogetherWeOwn/two-bot-next"
LANGUAGES = {"rust": "rust", "javascript-typescript": "javascript"}
SYSTEM_PATH = "/usr/bin:/bin"
SHA = re.compile(r"[0-9a-f]{40}")
MAX_SARIF = 30_000_000
CODEQL_VERSION = "2.27.6"
RUST_VERSION = "1.100.0"
STATIC_FIXTURE = Path("scripts/ci/fixtures/audio_receive")
STATIC_FIXTURE_TREE = b"4c9d5e17f9363ac36fc90b7d7e1be19170bd6bae"
SYSTEM_DIRS = ("/usr", "/bin", "/lib", "/lib64", "/etc/alternatives", "/etc/ld.so.cache")


def command(args, env, *, capture=False, timeout=1200):
    return subprocess.run(
        args, check=True, env=env, stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE if capture else None, timeout=timeout,
    ).stdout


def checkout(number, expected, root, env):
    index = root / "index"
    index.mkdir()
    source = root / "source"
    source.mkdir()
    git = ["git", "-C", index, "-c", "core.hooksPath=/dev/null"]
    command([*git, "init", "--quiet"], env)
    command([
        *git, "fetch", "--quiet", "--depth=1", "--no-tags", "--no-recurse-submodules",
        f"https://github.com/{REPOSITORY}.git", f"refs/pull/{number}/head",
    ], env, timeout=90)
    actual = command([*git, "rev-parse", "FETCH_HEAD"], env, capture=True).decode().strip()
    if actual != expected:
        raise ValueError("the fetched PR head differs from the requested commit")
    fixture = command([*git, "rev-parse", "--verify", f"{actual}:{STATIC_FIXTURE}"], env, capture=True)
    if fixture.strip() != STATIC_FIXTURE_TREE:
        raise ValueError("the excluded audio fixture differs from the reviewed tree")
    command([*git, "read-tree", actual], env)
    entries = command([*git, "ls-files", "--stage", "-z"], env, capture=True)
    if not entries or any(
        entry.split(b" ", 1)[0] not in (b"100644", b"100755")
        for entry in entries.rstrip(b"\0").split(b"\0")
    ):
        raise ValueError("the candidate tree must contain only regular files")
    command([*git, "checkout-index", "--all", f"--prefix={source}/"], env)
    return source


def sandbox(source, write_paths, read_paths, cwd, env, *, nested=False):
    args = [
        "/usr/bin/bwrap", "--unshare-all", "--unshare-user",
        *([] if nested else ["--disable-userns"]),
        "--cap-drop", "ALL", "--die-with-parent", "--new-session",
        "--clearenv", "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
    ]
    for path in SYSTEM_DIRS:
        args.extend(("--ro-bind-try", path, path))
    for path in (source, *read_paths):
        args.extend(("--ro-bind", path, path))
    for path in write_paths:
        args.extend(("--bind", path, path))
    args.extend(("--chdir", cwd))
    for key, value in env.items():
        args.extend(("--setenv", key, value))
    return [*args, "--"]


def rust_helper_arguments(source, scratch, toolchain, executable, *, working_dir=None):
    """Keep candidate processes separate from the extractor and its database."""
    cwd = working_dir or source
    if not cwd.is_relative_to(source) and not cwd.is_relative_to(scratch):
        raise ValueError("unexpected Rust helper working directory")
    env = {
        "PATH": f"{toolchain}/bin:{SYSTEM_PATH}",
        "HOME": str(scratch),
        "CARGO_HOME": str(scratch / "cargo"),
        "CARGO_BUILD_JOBS": "2",
        "CARGO_TARGET_DIR": str(scratch / "target"),
        "CARGO_NET_OFFLINE": "true",
        "LD_LIBRARY_PATH": str(toolchain / "lib"),
        "RUSTC_BOOTSTRAP": "1",
        "RUST_ANALYZER_INTERNALS_DO_NOT_USE": "1",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
    }
    return [*sandbox(source, (scratch,), (toolchain,), cwd, env), executable]


def rust_environment(root, source, toolchain, cache):
    wrappers = root / "wrappers"
    wrappers.mkdir()
    scratch = root / "cargo-sandbox"
    scratch.mkdir()
    (scratch / "cargo").mkdir()
    if cache:
        shutil.copytree(cache / "registry", scratch / "cargo/registry")
    for name, path in {
        "cargo": toolchain / "bin/cargo",
        "rustc": toolchain / "bin/rustc",
        "proc-macro": toolchain / "libexec/rust-analyzer-proc-macro-srv",
    }.items():
        if not path.is_file():
            raise ValueError(f"the pinned Rust toolchain lacks {name}")
        args = rust_helper_arguments(source, scratch, toolchain, path)
        helper = wrappers / name
        # The extractor invokes helpers from workspace member directories.
        # Carry that working directory into the sandbox without shell interpolation.
        prefix, suffix = args[:args.index("--chdir")], args[args.index("--chdir") + 2:]
        launch = f"{shlex.join(map(str, prefix))} --chdir \"$PWD\" {shlex.join(map(str, suffix))} \"$@\""
        failures = shlex.quote(str(wrappers / "cargo-check-failed"))
        successes = shlex.quote(str(wrappers / "cargo-check-workspaces"))
        log_template = shlex.quote(str(wrappers / "cargo-check-log.XXXXXX"))
        cargo = (
            'case "${1:-}" in metadata) set -- "$@" --locked ;; esac\n'
            'if [ "${1:-}" = check ]; then\n'
            f'  log=$(mktemp -d -- {log_template}) || exit 1\n'
            f'  {launch} > "$log/stdout" 2> "$log/stderr"\n'
            '  status=$?\n'
            '  if [ "$status" -eq 0 ]; then\n'
            f'    printf "%s\\0" "$PWD" >> {successes} || exit 1\n'
            '  else\n'
            '    printf "%s\\n" "$status" > "$log/status"\n'
            f'    printf "%s\\0" "$PWD" >> {failures}\n'
            '  fi\n'
            '  cat -- "$log/stdout"\n'
            '  cat -- "$log/stderr" >&2\n'
            '  exit "$status"\nfi\n'
        ) if name == "cargo" else ""
        refused_check = (
            f'if [ "${{1:-}}" = check ]; then printf "%s\\0" "$PWD" >> {failures}; fi; '
        ) if name == "cargo" else ""
        helper.write_text(
            "#!/bin/sh\n"
            f"case \"$PWD\" in {shlex.quote(str(source))}|{shlex.quote(str(source))}/*|"
            f"{shlex.quote(str(scratch))}|{shlex.quote(str(scratch))}/*) ;; *) {refused_check}exit 126;; esac\n"
            f"{cargo}exec {launch}\n"
        )
        helper.chmod(0o700)
    return {
        "PATH": f"{wrappers}:{SYSTEM_PATH}",
        "CARGO": str(wrappers / "cargo"),
        "RUSTC": str(wrappers / "rustc"),
        "CODEQL_EXTRACTOR_RUST_OPTION_PROC_MACRO_SERVER": str(wrappers / "proc-macro"),
        "CODEQL_EXTRACTOR_RUST_OPTION_SYSROOT": str(toolchain),
        "CODEQL_EXTRACTOR_RUST_OPTION_CARGO_TARGET_DIR": str(scratch / "target"),
        "CODEQL_EXTRACTOR_RUST_OPTION_BUILD_SCRIPT_COMMAND":
            f"{wrappers}/cargo,check,--workspace,--all-features,--locked,--offline,--message-format=json",
    }


def blocked_findings(path, language):
    if not 0 < path.stat().st_size <= MAX_SARIF:
        raise ValueError("missing or oversized analysis result")
    sarif = decode_json(path.read_bytes())
    if sarif["version"] != "2.1.0" or len(sarif["runs"]) != 1:
        raise ValueError("unexpected CodeQL SARIF envelope")
    run = sarif["runs"][0]
    driver = run["tool"]["driver"]
    if (driver["name"] != "CodeQL" or driver["semanticVersion"] != CODEQL_VERSION
            or run["automationDetails"]["id"] != f"/language:{language}/"):
        raise ValueError("unexpected analysis tool, version or language")
    invocations = run["invocations"]
    notes = [note for item in invocations for key in
             ("toolExecutionNotifications", "toolConfigurationNotifications") for note in item.get(key, [])]
    if not invocations or any(item["executionSuccessful"] is not True for item in invocations) or any(
        note.get("level") == "error" or "semantic analyzer unavailable (unable to load manifest)"
        in note.get("message", {}).get("text", "") for note in notes
    ):
        raise ValueError("CodeQL reported incomplete analysis")
    extractor = "rust" if language == "rust" else "js"
    if not any(note.get("descriptor", {}).get("id") == f"{extractor}/diagnostics/successfully-extracted-files"
               for note in notes):
        raise ValueError("CodeQL reported no successfully extracted files")
    blocked = 0
    for result in run["results"]:
        # CodeQL query packs may appear in tool.extensions. Use the result's
        # rule reference to resolve the exact component and rule metadata.
        ref = result.get("rule", {})
        component = ref.get("toolComponent", {}).get("index", -1)
        rule_index = ref.get("index", result.get("ruleIndex", -1))
        if type(component) is not int or component < -1 or type(rule_index) is not int or rule_index < 0:
            raise ValueError("invalid SARIF rule reference")
        tool = driver if component == -1 else run["tool"]["extensions"][component]
        rule = tool["rules"][rule_index]
        if rule["id"] != result["ruleId"]:
            raise ValueError("inconsistent SARIF rule reference")
        level = result.get("level", rule.get("defaultConfiguration", {}).get("level", "warning"))
        raw_severity = rule.get("properties", {}).get("security-severity")
        severity = float(raw_severity) if raw_severity is not None else 0
        if level not in ("none", "note", "warning", "error") or not 0 <= severity <= 10:
            raise ValueError("invalid SARIF severity")
        blocked += level == "error" or severity >= 7
    return blocked


def require_rust_check(wrappers, source):
    expected = {source, *(lock.parent for lock in source.rglob("Cargo.lock")
                          if not lock.relative_to(source).is_relative_to(STATIC_FIXTURE))}
    report = wrappers / "cargo-check-workspaces"
    completed = set(report.read_text().split("\0")) if report.is_file() else set()
    failure = wrappers / "cargo-check-failed"
    missing = sorted(str(path.relative_to(source)) for path in expected if str(path) not in completed)
    if failure.exists() or missing:
        failed = sorted(set(failure.read_text().strip("\0").split("\0"))) if failure.exists() else []
        for log in sorted(wrappers.glob("cargo-check-log.*/status")):
            for name in ("stderr", "stdout"):
                path = log.with_name(name)
                with path.open("rb") as stream:
                    stream.seek(max(0, path.stat().st_size - 4000))
                    tail = stream.read(4000).decode(errors="replace")
                print(f"Isolated Cargo check {name} tail: {tail!r}", flush=True)
        raise ValueError(f"CodeQL did not complete all isolated Cargo checks (missing: {missing!r}, failed: {failed!r})")


def scan(args, root):
    args.output.mkdir(mode=0o700)
    home = root / "home"
    home.mkdir()
    env = {
        "PATH": SYSTEM_PATH, "HOME": str(home), "LC_ALL": "C.UTF-8",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_TERMINAL_PROMPT": "0",
    }
    source = checkout(args.pr, args.head, root, env)
    rustc = command([args.rust_toolchain / "bin/rustc", "--version"], env, capture=True, timeout=30)
    if rustc.decode().split()[1] != RUST_VERSION:
        raise ValueError("unexpected Rust toolchain version")
    config = root / "code-scanning.yml"
    config.write_text(f"paths-ignore:\n  - {STATIC_FIXTURE}\n")
    result = {}
    for language, cli_language in LANGUAGES.items():
        engine = (args.bundle / language / "codeql/codeql").resolve(strict=True)
        work = root / language
        work.mkdir()
        database = work / "database"
        sarif = work / f"{language}.sarif"
        extractor = rust_environment(root, source, args.rust_toolchain, args.cargo_cache) if language == "rust" else {}
        read_paths = [engine.parent, config]
        write_paths = [work, home]
        if extractor:
            read_paths.append(args.rust_toolchain)
            write_paths.extend((root / "cargo-sandbox", root / "wrappers"))
        isolated = sandbox(source, write_paths, read_paths, work, {**env, **extractor}, nested=bool(extractor))
        command([
            *isolated, engine, "database", "create", database, f"--source-root={source}",
            f"--codescanning-config={config}",
            f"--language={cli_language}", "--build-mode=none", "--threads=2",
        ], {**env, **extractor})
        if language == "rust":
            require_rust_check(root / "wrappers", source)
        command([
            *isolated, engine, "database", "analyze", database, "--threads=2", "--ram=12000",
            "--format=sarifv2.1.0", f"--output={sarif}",
            f"--sarif-category=/language:{language}",
        ], env)
        result[language] = {
            "blocked_findings": blocked_findings(sarif, language),
            "sha256": hashlib.sha256(sarif.read_bytes()).hexdigest(),
        }
    for language in LANGUAGES:
        shutil.copyfile(root / language / f"{language}.sarif", args.output / f"{language}.sarif")
    receipt = {"repository": REPOSITORY, "pr": args.pr, "head": args.head, "analyses": result,
               "completed_at": int(time.time()), "codeql": CODEQL_VERSION, "rust": RUST_VERSION}
    (args.output / "receipt.json").write_text(json.dumps(receipt, sort_keys=True) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pr", type=int, required=True)
    parser.add_argument("--head", required=True)
    parser.add_argument("--bundle", type=Path, required=True)
    parser.add_argument("--rust-toolchain", type=Path, required=True)
    parser.add_argument("--cargo-cache", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.pr < 1 or not SHA.fullmatch(args.head):
        parser.error("provide a positive PR number and a full lowercase commit SHA")
    args.rust_toolchain = args.rust_toolchain.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="trusted-codeql-") as directory:
        scan(args, Path(directory))


if __name__ == "__main__":
    main()
