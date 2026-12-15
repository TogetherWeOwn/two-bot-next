#!/usr/bin/env python3
"""Refuse any staging music candidate whose source is not the reviewed, pinned revision.

Usage: music_candidate.py <name>. Reads wrangler/staging/b3-candidates.json from the trusted
checkout, then checks that the pinned commit exists locally and that each pinned path has
exactly the recorded git object. Prints the commit on success.
"""
import re
import subprocess
import sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = ROOT / "wrangler/staging/b3-candidates.json"
OBJECT = re.compile(r"[0-9a-f]{40}")
PATHS = ("wrangler", "crates/music-worker", "crates/bot/src/music_commands.rs")


class Refused(Exception):
    pass


def git(*args):
    result = subprocess.run(["git", "-C", str(ROOT), *args], capture_output=True, text=True, check=False)
    return result.stdout.strip() if result.returncode == 0 else None


def verify(name, manifest):
    entry = manifest.get(name)
    if not isinstance(entry, dict):
        raise Refused("unknown candidate")
    commit, trees = entry.get("commit"), entry.get("trees")
    if not isinstance(commit, str) or not OBJECT.fullmatch(commit) or not isinstance(trees, dict) or set(trees) != set(PATHS):
        raise Refused("malformed candidate")
    if git("cat-file", "-t", commit) != "commit":
        raise Refused("pinned commit is not present")
    for path in PATHS:
        if git("rev-parse", f"{commit}:{path}") != trees[path]:
            raise Refused(f"source differs from the reviewed revision at {path}")
    return commit


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: music_candidate.py <name>")
    try:
        print(verify(sys.argv[1], decode_json(MANIFEST.read_text())))
    except Refused as error:
        sys.exit(f"refused: {error}")


if __name__ == "__main__":
    main()
