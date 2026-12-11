#!/usr/bin/env python3
"""Fail when a tracked Markdown file links to a repository path or heading that does not exist.

Agents rename or delete a file, or reword a heading, without opening the docs that link
to it. This check resolves every relative Markdown link (and its #anchor, for Markdown
targets) against the tracked tree. Links that were already dead are listed in BASELINE, so
only a change that adds a dead link fails. Fixing a listed link also fails until --baseline
drops it, so the baseline only shrinks.

    python3 scripts/ci/check_doc_links.py            # check the working tree
    python3 scripts/ci/check_doc_links.py --baseline # rewrite BASELINE from today's dead links
"""

import argparse
import os
import re
import subprocess
import sys
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[2]
BASELINE = Path(__file__).with_name("doc-links-baseline.txt")

FENCE = re.compile(r"^\s*(```|~~~)")
INLINE_CODE = re.compile(r"`+[^`]*`+")
INLINE_LINK = re.compile(r"!?\[[^\]]*\]\(\s*<?([^)\s>]+)>?(?:\s+\"[^\"]*\")?\s*\)")
REFERENCE_DEF = re.compile(r"^\s{0,3}\[[^\]]+\]:\s*<?(\S+?)>?(?:\s+.*)?$")
HEADING = re.compile(r"^\s{0,3}#{1,6}\s+(.*?)\s*#*\s*$")
HTML_ANCHOR = re.compile(r"<a\s+[^>]*(?:name|id)=\"([^\"]+)\"", re.IGNORECASE)
LINE_ANCHOR = re.compile(r"^L\d+(-L\d+)?$")
EXTERNAL = re.compile(r"^[a-z][a-z0-9+.-]*:", re.IGNORECASE)


def slug(heading):
    """GitHub's heading anchor: lowercase, drop punctuation but hyphens, spaces become hyphens."""
    text = re.sub(r"<[^>]+>", "", heading)
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", text)
    text = text.replace("`", "").strip().lower()
    text = re.sub(r"[^\w\- ]", "", text)
    return text.replace(" ", "-")


def markdown_lines(text):
    """Lines outside fenced code blocks."""
    fenced = False
    for number, line in enumerate(text.splitlines(), 1):
        if FENCE.match(line):
            fenced = not fenced
        elif not fenced:
            yield number, line


def anchors(path, cache):
    if path not in cache:
        found, seen = set(), {}
        for _, line in markdown_lines(path.read_text(encoding="utf-8", errors="replace")):
            found.update(HTML_ANCHOR.findall(line))
            heading = HEADING.match(line)
            if heading:
                base = slug(heading.group(1))
                count = seen.get(base, 0)
                seen[base] = count + 1
                found.add(base if count == 0 else f"{base}-{count}")
        cache[path] = found
    return cache[path]


def tracked_paths():
    listed = subprocess.run(
        ["git", "ls-files", "-z"], cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout
    files = {ROOT / name for name in listed.split("\0") if name}
    return files | {parent for path in files for parent in path.parents}


def dead_links():
    tracked, cache = tracked_paths(), {}
    for source in sorted(path for path in tracked if path.suffix == ".md" and path.is_file()):
        name = source.relative_to(ROOT).as_posix()
        for number, line in markdown_lines(source.read_text(encoding="utf-8", errors="replace")):
            line = INLINE_CODE.sub("", line)
            targets = INLINE_LINK.findall(line)
            reference = REFERENCE_DEF.match(line)
            if reference:
                targets.append(reference.group(1))
            for target in targets:
                if EXTERNAL.match(target) or target.startswith("{{"):
                    continue
                path_part, _, anchor = target.partition("#")
                path_part = unquote(path_part.split("?", 1)[0])
                if path_part.startswith("/"):
                    resolved = ROOT / path_part.lstrip("/")
                elif path_part:
                    resolved = Path(os.path.normpath(source.parent / path_part))
                else:
                    resolved = source
                if resolved not in tracked:
                    yield name, number, target, "missing path"
                elif anchor and resolved.suffix == ".md" and not LINE_ANCHOR.match(anchor):
                    if unquote(anchor).lower() not in anchors(resolved, cache):
                        yield name, number, target, "missing heading"


def key(name, target):
    return f"{name} -> {target}"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--baseline", action="store_true", help="rewrite the baseline from today's dead links")
    args = parser.parse_args(argv)

    found = list(dead_links())
    keys = {key(name, target) for name, _, target, _ in found}
    if args.baseline:
        BASELINE.write_text("".join(f"{entry}\n" for entry in sorted(keys)))
        print(f"wrote {len(keys)} known dead links to {BASELINE.relative_to(ROOT)}")
        return 0

    known = set(BASELINE.read_text().splitlines()) if BASELINE.exists() else set()
    new = [entry for entry in found if key(entry[0], entry[2]) not in known]
    for name, number, target, reason in new:
        print(f"{name}:{number}: dead link {target} ({reason}). Point it at the file or heading that exists now, or drop the link.")
    fixed = sorted(known - keys)
    for entry in fixed:
        print(f"fixed, still in the baseline: {entry}")
    if fixed:
        print(f"Run `python3 scripts/ci/check_doc_links.py --baseline` to drop the {len(fixed)} fixed entries.")
    return 1 if new or fixed else 0


if __name__ == "__main__":
    sys.exit(main())
