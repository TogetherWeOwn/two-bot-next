#!/usr/bin/env python3
"""List which workspace crates a change can affect.

usage: scope.py CHECKOUT BASE_COMMIT HEAD_COMMIT

A crate can only behave differently when one of these changed: a file in its own
folder, a workspace crate it depends on (directly or not, test dependencies
included), a path outside its folder that its code names, or the dependency
versions. Prints one line per crate, then whether the versions changed. A path is
a string with "../" in it, read from the file's folder and from the crate's.
"""
import json
import os
import pathlib
import re
import subprocess
import sys


def outside(root, folder):
    """Paths outside `folder` that its Rust strings name."""
    found = set()
    for file in (root / folder).rglob("*.rs"):
        for text in re.findall(r'"([^"\n]*\.\./[^"\n]*|[^"\n]*/\.\.)"', file.read_text()):
            for start in (file.parent, root / folder):
                path = pathlib.Path(os.path.normpath(f"{start}/{text}"))
                if path.exists() and path.is_relative_to(root) and not path.is_relative_to(root / folder):
                    found.add(path.relative_to(root))
    return found


def main(repo, base, head):
    def changed(*paths):
        return subprocess.run(["git", "-C", repo, "diff", "--name-only", base, head, "--", *paths],
                              capture_output=True, text=True, check=True).stdout.split()

    meta = json.loads(subprocess.run(["cargo", "metadata", "--format-version", "1", "--no-deps"],
                                     cwd=repo, capture_output=True, text=True, check=True).stdout)
    root = pathlib.Path(meta["workspace_root"])
    folders, needs = {}, {}
    for package in meta["packages"]:
        folders[package["name"]] = pathlib.Path(package["manifest_path"]).parent.relative_to(root)
        needs[package["name"]] = {d["name"] for d in package["dependencies"] if d.get("path")}
    # The root package owns only its own source folder.
    own = {name: changed(str(folder) if folder.parts else "src") for name, folder in folders.items()}
    everything = changed()
    print("crate\town files changed\tchanged crates it depends on\toutside paths it names\tof those, changed")
    for name, folder in sorted(folders.items()):
        found, todo = set(), list(needs[name])
        while todo:
            if (crate := todo.pop()) not in found:
                found.add(crate)
                todo += needs[crate]
        paths = outside(root, folder if folder.parts else pathlib.Path("src"))
        hit = sorted(str(p) for p in paths if any(pathlib.Path(f).is_relative_to(p) for f in everything))
        print(name, len(own[name]), " ".join(sorted(c for c in found - {name} if own[c])) or "none",
              len(paths), " ".join(hit) or "none", sep="\t")
    print("dependency versions changed:", changed("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo") or "no")


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    main(*sys.argv[1:])
