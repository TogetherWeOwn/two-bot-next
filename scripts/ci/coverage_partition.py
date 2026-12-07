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
4. records the binary's listing digest in ``TWO_COV_INVENTORY``, runs it with
   ``--logfile`` and fails unless libtest's result log names exactly those
   tests as passed or ignored. Otherwise the libtest exit status reaches Cargo.

Partitions 0..n-1 are disjoint and cover the whole sweep when every shard lists
the same tests; the merge checks every k has a shard and that a sweep's shards
recorded one inventory. ``TWO_COV_INNER_RUNNER`` keeps an existing runner.
The ignored sweep sets ``TWO_COV_SKIP_MEMBER_MODERATION_DB=1`` to leave that
test binary to its dedicated coverage leg.
"""

import hashlib
import os
import re
import resource
import shlex
import subprocess
import sys
import tempfile

PARTITION_ENV = "TWO_COV_PARTITION"
INVENTORY_ENV = "TWO_COV_INVENTORY"
INNER_RUNNER_ENV = "TWO_COV_INNER_RUNNER"
# Linux caps argv+envp near 2 MiB; stay well below it.
ARG_BUDGET = 1_000_000
LIST_TIMEOUT_SECONDS = 300
# A larger listing fails (SIGXFSZ) and a larger result log is rejected, instead
# of filling memory.
OUTPUT_CAP_BYTES = 64 * 1024 * 1024


def parse_partition(value):
    match = re.fullmatch(r"(0|[1-9][0-9]*)/([1-9][0-9]*)", value)
    if not match:
        raise ValueError(f"{PARTITION_ENV} must be k/n, got {value!r}")
    index, count = int(match[1]), int(match[2])
    if index >= count:
        raise ValueError(f"{PARTITION_ENV} index {index} is outside 0..{count - 1}")
    return index, count


def parse_list(output):
    """Entries of libtest's --list output; its closing summary must match them."""
    lines = [line for line in output.splitlines() if line]
    summary = re.fullmatch(r"(\d+) tests?, (\d+) benchmarks?", lines.pop() if lines else "")
    entries = [re.fullmatch(r"(.+): (test|benchmark)", line) for line in lines]
    if not summary or not all(entries) or [int(summary[1]), int(summary[2])] != [
            sum(entry[2] == kind for entry in entries) for kind in ("test", "benchmark")]:
        raise ValueError("libtest --list output lacks a matching summary or has unknown lines")
    names = [entry[1] for entry in entries]
    if len(names) != len(set(names)):
        raise ValueError("duplicate libtest test name in one binary")
    return sorted(names)


def select(names, index, count):
    return sorted(names)[index::count]


def cap_file_size():
    resource.setrlimit(resource.RLIMIT_FSIZE, (OUTPUT_CAP_BYTES, OUTPUT_CAP_BYTES))


def listing(command):
    # Listing runs no test. Discard its coverage profile so the report does
    # not merge two extra empty profiles per binary.
    env = dict(os.environ, LLVM_PROFILE_FILE=os.devnull)
    with tempfile.TemporaryFile("w+") as out:
        subprocess.run(command + ["--list"], env=env, stdout=out, check=True,
                       timeout=LIST_TIMEOUT_SECONDS, preexec_fn=cap_file_size)
        out.seek(0)
        return parse_list(out.read())


def completed(results):
    """Names libtest's --logfile records as passed (``ok <name>``).

    Ignored tests are recorded as ``ignored [: <reason>] <name>``, and a reason
    may span lines, so only ``ok`` records count. Any ``failed`` record fails.
    ``--report-time`` appends `` <0.000s>`` to a record; the suffix is not part
    of the name.
    """
    lines = results.splitlines()
    if any(line.startswith("failed") for line in lines):
        raise ValueError("libtest result log records a failed test")
    return sorted({match[1] for line in lines if (match := re.fullmatch(r"ok (\S+)(?: <\d+\.\d{3}s>)?", line))})


def runnable(final, chosen, args):
    """The selected tests libtest runs: without --ignored/--include-ignored,
    the selection minus its ignored tests."""
    if "--ignored" in args or "--include-ignored" in args:
        return chosen
    return sorted(set(chosen) - set(listing(final + ["--ignored"])))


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
    label = os.path.basename(argv[0])
    # Under the pinned Cargo build-dir layout, the path identifies the owning
    # package even when another crate gives its integration test the same name.
    if (os.environ.get("TWO_COV_SKIP_MEMBER_MODERATION_DB") == "1"
            and "--ignored" in argv[1:]
            and re.search(r"(?:^|/)build/two-bot-core/[0-9a-f]{16}/out/"
                          r"member_moderation_db-[0-9a-f]{16}\Z", argv[0])):
        print(f"{label}: reserved for a dedicated coverage leg", flush=True)
        return 0
    command = shlex.split(os.environ.get(INNER_RUNNER_ENV, "")) + list(argv)
    raw = os.environ.get(PARTITION_ENV, "")
    if not raw:
        os.execvp(command[0], command)
    try:
        index, count = parse_partition(raw)
        inventory = os.environ.get(INVENTORY_ENV, "")
        if not inventory:
            raise ValueError(f"{INVENTORY_ENV} must name the inventory file")
        final, names, chosen = plan(command, index, count)
        expected = runnable(final, chosen, argv[1:]) if final else []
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
    with tempfile.TemporaryDirectory(prefix="coverage-partition-") as scratch:
        results = os.path.join(scratch, "results.log")
        # The result log is the run's receipt: a binary that exits 0 before
        # finishing its selection fails here.
        # No file-size limit here: the tests themselves may write large files.
        code = subprocess.run(final + ["--logfile", results]).returncode
        if code:
            return code if code > 0 else 1
        try:
            with open(results, encoding="utf-8") as log:
                records = log.read(OUTPUT_CAP_BYTES + 1)
            if len(records) > OUTPUT_CAP_BYTES or completed(records) != expected:
                raise ValueError("libtest did not complete every selected test")
        except (OSError, ValueError) as error:
            print(f"::error::coverage partition {raw}: {label}: {error}", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
