#!/usr/bin/env python3
"""List tests that pass without testing anything, because they skip themselves.

usage: self_skips.py CHECKOUT COMMIT LCOV

Such a test prints a message with the word "skip" and returns. The test runner
hides the message, so this looks for the line that prints it in the coverage
report. Prints the lines that ran, with how often.
"""
import subprocess
import sys

import compare_coverage


def main(repo, commit, lcov):
    hits = compare_coverage.read(lcov)
    found = subprocess.run(["git", "-C", repo, "grep", "-n", "-i", "-E", r'eprintln!\("skip', commit, "--", "crates/*.rs"],
                           capture_output=True, text=True, check=True).stdout
    for line in found.splitlines():
        _, name, number, text = line.split(":", 3)
        if count := hits.get(name, {}).get(int(number)):
            print(f"{name}:{number}", count, text.strip(), sep="\t")


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    main(*sys.argv[1:])
