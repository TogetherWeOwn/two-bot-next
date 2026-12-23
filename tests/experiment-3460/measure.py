#!/usr/bin/env python3
"""Measure Docker images: compressed bytes, unpacked bytes and what fills them.

    python3 measure.py [--platform linux/amd64] IMAGE [IMAGE ...]

Reads `docker image save`, so it needs no registry. `compressed` is the sum of
the gzip layer blobs. It is not a measured download, because a host skips the
layers it already has. It is only meaningful when the daemon keeps the original
blobs (containerd image store, or a BuildKit export), so an uncompressed layer
blob is refused. `unpacked` is the sum of the layer tar streams, and `files` is
the regular-file bytes left in the merged filesystem. A file replaced by a later
layer counts in `unpacked`, not `files`.
"""

import argparse
import gzip
import io
import json
import subprocess
import tarfile

GROUPS = (
    ("program", ("home/nonroot/two-bot", "music-worker")),
    ("libdave", ("opt/dave/lib/",)),
    ("charset converters", ("usr/lib/x86_64-linux-gnu/gconv/",)),
    ("time zones", ("usr/share/zoneinfo/",)),
    ("shared libraries", ("usr/lib/x86_64-linux-gnu/", "lib/x86_64-linux-gnu/", "usr/lib64/", "lib64/")),
    ("CA certificates", ("etc/ssl/",)),
    ("docs and licenses", ("usr/share/doc/", "usr/share/common-licenses/", "opt/dave/licenses/")),
    ("package records", ("var/lib/dpkg/",)),
)


def group(path):
    return next((name for name, prefixes in GROUPS if path.startswith(prefixes)), "other")


def measure(image, platform):
    saved = subprocess.run(["docker", "image", "save", "--platform", platform, image],
                           check=True, capture_output=True, timeout=300).stdout
    with tarfile.open(fileobj=io.BytesIO(saved)) as archive:
        def read(name):
            return archive.extractfile(name).read()

        manifest, = json.loads(read("manifest.json"))
        config = json.loads(read(manifest["Config"]))
        if f"{config['os']}/{config['architecture']}" != platform:
            raise SystemExit(f"{image} is {config['os']}/{config['architecture']}, not {platform}")
        compressed = unpacked = 0
        files = {}
        for name in manifest["Layers"]:
            blob = read(name)
            if blob[:2] != b"\x1f\x8b":
                raise SystemExit(f"{image}: layer {name} is not gzip, so its compressed size is unknown")
            layer = gzip.decompress(blob)
            compressed += len(blob)
            unpacked += len(layer)
            with tarfile.open(fileobj=io.BytesIO(layer)) as tar:
                for member in tar:
                    path = member.name.removeprefix("./")
                    if path.rsplit("/", 1)[-1].startswith(".wh."):
                        raise SystemExit(f"{image}: whiteout {path} is not supported")
                    files.pop(path, None)
                    if member.isreg():
                        files[path] = member.size
    groups = {}
    for path, size in files.items():
        groups[group(path)] = groups.get(group(path), 0) + size
    return {"image": image, "platform": platform, "layers": len(manifest["Layers"]),
            "compressed": compressed, "unpacked": unpacked,
            "files": sum(files.values()), "file_count": len(files),
            "groups": dict(sorted(groups.items(), key=lambda item: -item[1]))}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("images", nargs="+", metavar="IMAGE")
    parser.add_argument("--platform", default="linux/amd64")
    args = parser.parse_args()
    print(json.dumps([measure(image, args.platform) for image in args.images], indent=2))


if __name__ == "__main__":
    main()
