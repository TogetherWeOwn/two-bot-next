#!/usr/bin/env python3
"""Refuse any staging music candidate whose source is not the reviewed, pinned revision.

Usage: music_candidate.py <name>. Reads wrangler/staging/b3-candidates.json from the trusted
checkout, then checks that the pinned commit exists locally and that each pinned path has
exactly the recorded git object. Prints the commit on success.

`music_candidate.py text <name>` prints, from that verified revision's source, what a member is
shown when the Worker refuses a start: two-bot's reply to a 403 for Play, Resume and Previous, and
the music card's reply to a refused button. This is the revision's source, not a Discord client.
"""
import json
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
    if (not isinstance(commit, str) or not OBJECT.fullmatch(commit) or not isinstance(trees, dict) or set(trees) != set(PATHS)
            or not all(isinstance(tree, str) and OBJECT.fullmatch(tree) for tree in trees.values())):
        raise Refused("malformed candidate")
    if git("cat-file", "-t", commit) != "commit":
        raise Refused("pinned commit is not present")
    for path in PATHS:
        if git("rev-parse", f"{commit}:{path}") != trees[path]:
            raise Refused(f"source differs from the reviewed revision at {path}")
    return commit


COMMAND_REFUSAL = re.compile(r'const NOT_PERMITTED: &str =\s*"([^"]+)";')
COMMAND_MAPPING = re.compile(r"StatusCode::FORBIDDEN\s*if play \|\| matches!\(control, Control::Resume \| Control::Previous\) =>\s*\{\s*Ok\(Reply::NotPermitted\)")
CARD_REFUSAL = re.compile(r"export const notPermitted = \(channel: string\) => `([^`]+)`;")


def refusal_text(commit):
    """The member-facing refusal text a verified revision's source holds, or None where it has none. Refuses when Git
    cannot read the source, so a failed read never reads as source without the text."""
    commands = git("show", f"{commit}:crates/bot/src/music_commands.rs")
    card = git("show", f"{commit}:wrangler/src/music/guild.ts")
    if commands is None or card is None:
        raise Refused("the reviewed revision's source cannot be read")
    command = COMMAND_REFUSAL.search(commands)
    button = CARD_REFUSAL.search(card)
    return {
        "slash_command_403": command.group(1) if command and COMMAND_MAPPING.search(commands) else None,
        "card_button_refused": button.group(1).replace("${channel}", "{room}") if button else None,
        "evidence": "pinned source, not a Discord client",
    }


def main():
    args = sys.argv[1:]
    if len(args) not in (1, 2) or len(args) == 2 and args[0] != "text":
        sys.exit("usage: music_candidate.py [text] <name>")
    try:
        commit = verify(args[-1], decode_json(MANIFEST.read_text()))
        print(json.dumps(refusal_text(commit), indent=2) if args[0] == "text" else commit)
    except Refused as error:
        sys.exit(f"refused: {error}")


if __name__ == "__main__":
    main()
