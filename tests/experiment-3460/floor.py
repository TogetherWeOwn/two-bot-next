#!/usr/bin/env python3
"""Show how small the bot program can get, against 5% of today's image.

    python3 floor.py UNSTRIPPED_TWO_BOT

Build the input with `CARGO_PROFILE_RELEASE_STRIP=none cargo build --release
--locked -p two-bot`. Prints the stripped program under each compressor, then
the machine code of this repository's own functions alone, with every
dependency, the standard library, all data and the whole base image left out.
"""

import json
import lzma
from pathlib import Path
import re
import subprocess
import sys
import tempfile

IMAGE = {"compressed": 16_067_215, "unpacked": 38_827_008}
OWN = re.compile(r"\b(two_bot(?:_core|_discord|_store|_cutover)?|music_core)::")
BEST = 9 | lzma.PRESET_EXTREME


def output(*command, **options):
    return subprocess.run(command, check=True, capture_output=True, **options).stdout


def text_section(path):
    for line in output("readelf", "-SW", path, text=True).splitlines():
        if match := re.match(r"\s*\[\s*\d+\]\s+\.text\s+\S+\s+(\w+)\s+(\w+)\s+(\w+)", line):
            return [int(value, 16) for value in match.groups()]
    raise SystemExit(f"{path} has no .text section")


def own_code(path):
    address, offset, size = text_section(path)
    data, code = Path(path).read_bytes(), {}
    for line in output("nm", "-S", "-C", "--defined-only", path, text=True).splitlines():
        fields = line.split(" ", 3)
        if len(fields) == 4 and fields[2] in "tT" and OWN.search(fields[3]):
            start, length = int(fields[0], 16), int(fields[1], 16)
            if address <= start < address + size:
                at = start - address + offset
                code[start] = data[at:at + length]
    if not code:
        raise SystemExit(f"{path} has no function symbols: build it with CARGO_PROFILE_RELEASE_STRIP=none")
    return size, code


def main():
    path = sys.argv[1]
    with tempfile.NamedTemporaryFile() as stripped:
        output("strip", "--strip-all", "-o", stripped.name, path)
        program = Path(stripped.name).read_bytes()
    text, code = own_code(path)
    joined = b"".join(code.values())
    print(json.dumps({
        "target": {name: size // 20 for name, size in IMAGE.items()},
        "stripped_program": {
            "bytes": len(program),
            "gzip -9": len(output("gzip", "-9", "-c", input=program)),
            "zstd -19": len(output("zstd", "-19", "-c", "-q", input=program)),
            "xz -9e": len(lzma.compress(program, preset=BEST))},
        "own_functions": {"count": len(code), "bytes": len(joined), "text_section_bytes": text,
                          "xz -9e": len(lzma.compress(joined, preset=BEST))},
    }, indent=2))


if __name__ == "__main__":
    main()
