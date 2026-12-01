"""Check Cargo's locked packages and Rust source for known audio-receive APIs."""

import argparse
import re
import sys
import tomllib
from pathlib import Path

DENYLIST = Path(__file__).with_name("audio-receive-denylist.toml")
RUST_PATHS = (
    "*.rs", "crates/**/*.rs", "src/**/*.rs", "tests/**/*.rs", "examples/**/*.rs", "benches/**/*.rs",
)
BLOCKED = (
    "Blocked: TWO Privacy Policy v12 promises TWO Bot never listens to, records or "
    "stores voice/audio in voice channels. Adding audio-receive code needs a Privacy "
    "& Legal review first."
)


def load_toml(path: Path) -> dict:
    with path.open("rb") as file:
        return tomllib.load(file)


def check(root: Path) -> list[str]:
    denylist = load_toml(DENYLIST)
    package_pattern = re.compile("|".join(denylist["packages"]))
    source_pattern = re.compile("|".join(denylist["rust"]))
    packages = load_toml(root / "Cargo.lock")["package"]
    sources = sorted(path for pattern in RUST_PATHS for path in root.glob(pattern))
    if not packages or not sources:
        raise ValueError("expected packages in Cargo.lock and workspace Rust files")

    violations = []
    for package in packages:
        name = package["name"]
        if package_pattern.fullmatch(name.lower().replace("_", "-")):
            violations.append(f"Cargo.lock: disallowed package {name!r}")

    for path in sources:
        source = path.read_text(encoding="utf-8")
        match = source_pattern.search(source)
        if match:
            line = source.count("\n", 0, match.start()) + 1
            filename = path.relative_to(root).as_posix().encode("unicode_escape").decode("ascii")
            violations.append(f"{filename}:{line}: disallowed audio-receive marker")
    return violations


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args()
    try:
        violations = check(args.root)
    except (OSError, ValueError, KeyError) as error:
        print(f"Audio-receive check failed to scan: {error}", file=sys.stderr)
        return 1
    if violations:
        print(BLOCKED, *violations, sep="\n", file=sys.stderr)
        return 1
    print("Audio-receive check passed (Cargo.lock and workspace Rust files).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
