#!/usr/bin/env python3
"""Compile each crate's test files into its shared `it` program, in a CI checkout only.

Linking one program per test file is most of the test build. This moves entries from the
`test` list in Cargo.toml to tests/integration_tests.rs.
The repository keeps one program per file, so `cargo test --test <file>` still works.

A file stays separate when it, or a module it loads, could behave differently beside others:
it changes process-wide state, starts itself again by test name, or names its crate root.
A long file stays separate too, so that it has a time limit of its own.
"""

from pathlib import Path
import re
import sys
import tomllib

from side_by_side import EXCLUSIVE

ROOT = Path(__file__).resolve().parents[2]
SEPARATE = re.compile(
    r"\bcrate::|\$crate|macro_export"
    r"|set_global_default|\bset_default\(|with_default\(|tracing_subscriber|set_hook\("
    r"|\bset_var\(|\bremove_var\(|set_current_dir\(|current_exe\(")
LOCKED_BY_NAME = {name for _, name in EXCLUSIVE}
# Together with these, the shared program of the cutover crate took more than 900 seconds.
LONG = {"gateway_milestone_rollback", "rollback_erased_members"}
# Only the last attribute may share a line with `mod`: letting any of them do so takes exponential time.
MODULE = re.compile(
    r'(?m)^[ \t]*(?:#\[path = "([^"]+)"\]\s*)?(?:#\[[^\n]*\][ \t]*\n\s*)*(?:#\[[^\n]*\][ \t]*)?'
    r'(?:pub(?:\([^)]*\))? )?mod (\w+);')
ENTRY = re.compile(r'\s*\{ name = "([^"]+)", path = "[^"]+" \},?\s*')


def sources(path, nested_in):
    text = path.read_text()
    texts = [text]
    for given, name in MODULE.findall(text):
        candidates = [path.parent / given] if given else [
            nested_in / f"{name}.rs", nested_in / name / "mod.rs"]
        found = next((candidate for candidate in candidates if candidate.is_file()), None)
        if found is None:
            return None
        own_folder = found.parent if given or found.name == "mod.rs" else found.with_suffix("")
        inner = sources(found, own_folder)
        if inner is None:
            return None
        texts += inner
    return texts


def can_share(crate, test):
    if set(test) != {"name", "path"} or test["name"] in LOCKED_BY_NAME | LONG | {"it"}:
        return False
    path = crate / test["path"]
    texts = sources(path, path.parent) if path.parent == crate / "tests" else None
    return texts is not None and not any(SEPARATE.search(text) for text in texts)


def share(crate):
    manifest, suites = crate / "Cargo.toml", crate / "tests/integration_tests.rs"
    tests = tomllib.loads(manifest.read_text()).get("test", [])
    if not suites.is_file():
        return 0, len(tests)
    shared = {test["name"]: test["path"] for test in tests if can_share(crate, test)}
    kept = [line for line in manifest.read_text().splitlines(keepends=True)
            if not ((entry := ENTRY.fullmatch(line)) and entry[1] in shared)]
    manifest.write_text("".join(kept))
    remaining = {test["name"] for test in tomllib.loads(manifest.read_text()).get("test", [])}
    if remaining & shared.keys() or len(remaining) + len(shared) != len(tests):
        sys.exit(f"{manifest}: the test list is not one entry per line")
    with open(suites, "a") as file:
        for name, path in sorted(shared.items()):
            file.write(f'#[path = "{Path(path).name}"]\nmod {name};\n')
    return len(shared), len(remaining)


def main(root):
    for manifest in sorted(root.glob("crates/*/Cargo.toml")):
        shared, separate = share(manifest.parent)
        if shared:
            print(f"{manifest.parent.name}: {shared} files share one program, {separate} programs in all")


if __name__ == "__main__":
    main(Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT)
