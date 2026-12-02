#!/usr/bin/env python3
"""Cargo target runner that runs one partition of a coverage sweep.

The coverage-shard legs step installs this as Cargo's target runner. Cargo runs
it once per test binary as ``coverage_partition.py <binary> <libtest args>``.
When ``TWO_COV_PARTITION`` is empty or unset, the runner executes the binary
unchanged. When it is ``k/n``, the runner:

1. lists the binary with the original args, so libtest applies the
   original ``--ignored`` flag and substring ``--skip`` filters itself;
2. keeps every n-th name of the sorted listing, starting at k;
3. adds those names as ``--exact`` filters and lists again, failing closed
   unless libtest selects exactly those names;
4. records the binary's listing digest in ``TWO_COV_INVENTORY``, then execs
   that run so the libtest exit status reaches Cargo.

Partitions 0..n-1 are disjoint and cover the whole sweep when every shard lists
the same tests; the merge checks every k has a shard and that a sweep's shards
recorded one inventory. ``TWO_COV_INNER_RUNNER`` keeps an existing runner.
"""

import hashlib
import os
import re
import shlex
import subprocess
import sys

PARTITION_ENV = "TWO_COV_PARTITION"
INVENTORY_ENV = "TWO_COV_INVENTORY"
INNER_RUNNER_ENV = "TWO_COV_INNER_RUNNER"
# Linux caps argv+envp near 2 MiB; stay well below it.
ARG_BUDGET = 1_000_000
LIST_TIMEOUT_SECONDS = 300


def parse_partition(value):
    match = re.fullmatch(r"(0|[1-9][0-9]*)/([1-9][0-9]*)", value)
    if not match:
        raise ValueError(f"{PARTITION_ENV} must be k/n, got {value!r}")
    index, count = int(match[1]), int(match[2])
    if index >= count:
        raise ValueError(f"{PARTITION_ENV} index {index} is outside 0..{count - 1}")
    return index, count


def parse_list(output):
    names = []
    for line in output.splitlines():
        if not line:
            continue
        match = re.fullmatch(r"(.+): (?:test|benchmark)", line)
        if not match:
            raise ValueError(f"unknown libtest --list line: {line!r}")
        names.append(match[1])
    if len(names) != len(set(names)):
        raise ValueError("duplicate libtest test name in one binary")
    return sorted(names)


def select(names, index, count):
    return sorted(names)[index::count]


def listing(command):
    # Listing runs no test. Discard its coverage profile so the report does
    # not merge two extra empty profiles per binary.
    env = dict(os.environ, LLVM_PROFILE_FILE=os.devnull)
    result = subprocess.run(command + ["--list", "--format=terse"], env=env,
                            stdout=subprocess.PIPE, text=True, check=True,
                            timeout=LIST_TIMEOUT_SECONDS)
    return parse_list(result.stdout)


def plan(command, index, count):
    """Return the exact-filter command for this partition, or None if empty."""
    names = listing(command)
    chosen = select(names, index, count)
    if not chosen:
        return None, names, chosen
    final = command + ["--exact", *chosen]
    if sum(len(arg.encode()) + 1 for arg in final) > ARG_BUDGET:
        raise ValueError("libtest argument budget exceeded")
    if listing(final) != chosen:
        raise ValueError("exact filters select a different set than the partition")
    return final, names, chosen


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if not argv:
        print("::error::coverage_partition.py needs a test binary", file=sys.stderr)
        return 1
    command = shlex.split(os.environ.get(INNER_RUNNER_ENV, "")) + list(argv)
    raw = os.environ.get(PARTITION_ENV, "")
    if not raw:
        os.execvp(command[0], command)
    label = os.path.basename(argv[0])
    try:
        index, count = parse_partition(raw)
        inventory = os.environ.get(INVENTORY_ENV, "")
        if not inventory:
            raise ValueError(f"{INVENTORY_ENV} must name the inventory file")
        final, names, chosen = plan(command, index, count)
        digest = hashlib.sha256("\n".join(names).encode()).hexdigest()
        with open(inventory, "a", encoding="utf-8") as record:
            record.write(f"{label}\t{len(names)}\t{digest}\n")
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"::error::coverage partition {raw}: {label}: {error}", file=sys.stderr)
        return 1
    print(f"coverage partition {index}/{count}: {label}: {len(chosen)} of "
          f"{len(names)} listed tests", file=sys.stderr, flush=True)
    if final is None:
        return 0
    os.execvp(final[0], final)
    return 1  # unreachable: execvp replaces this process or raises


if __name__ == "__main__":
    raise SystemExit(main())
