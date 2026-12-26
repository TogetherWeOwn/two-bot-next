#!/usr/bin/env python3

import hashlib
import itertools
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
OUTPUT_CAP_BYTES = 64 * 1024 * 1024
# The libtest options that read the next argument as their value.
VALUE_OPTIONS = {"--color", "--format", "--logfile", "--shuffle-seed", "--skip", "--test-threads", "-Z"}


def parse_partition(value):
    match = re.fullmatch(r"(0|[1-9][0-9]*)/([1-9][0-9]*)", value)
    if not match:
        raise ValueError(f"{PARTITION_ENV} must be k/n, got {value!r}")
    index, count = int(match[1]), int(match[2])
    if index >= count:
        raise ValueError(f"{PARTITION_ENV} index {index} is outside 0..{count - 1}")
    return index, count


def parse_list(output):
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


def listing(command, filters=()):
    # Listing runs no test. Discard its coverage profile so the report does
    # not merge two extra empty profiles per binary.
    env = dict(os.environ, LLVM_PROFILE_FILE=os.devnull)
    with tempfile.TemporaryFile("w+") as out:
        subprocess.run([*command, "--list", "--", *filters], env=env, stdout=out, check=True,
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


def runnable(final, chosen, flags):
    """The selected tests libtest runs: without --ignored/--include-ignored,
    the selection minus its ignored tests."""
    if "--ignored" in flags or "--include-ignored" in flags:
        return chosen
    return sorted(set(chosen) - set(listing(final + ["--ignored"])))


def split_args(args):
    """Parse arguments as libtest does: options with their values, the flags
    among them, and positional filters. A value or a filter may look like a flag."""
    options, flags, filters = [], [], []
    rest = iter(args)
    for arg in rest:
        if arg == "--":
            filters.extend(rest)
        elif arg in VALUE_OPTIONS:
            options.extend([arg, *itertools.islice(rest, 1)])
        elif arg.startswith("-"):
            options.append(arg)
            flags.append(arg)
        else:
            filters.append(arg)
    return options, flags, filters


def plan(command, args, index, count):
    options, flags, filters = split_args(args)
    names = listing([*command, *options], filters)
    chosen = select(names, index, count)
    if not chosen:
        return None, names, chosen
    # The chosen names replace the original filters, which would select their
    # own tests again. libtest rejects a repeated --exact.
    exact = [] if "--exact" in flags else ["--exact"]
    final = [*command, *options, *exact, *chosen]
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
    _, flags, _ = split_args(argv[1:])
    # Under the pinned Cargo build-dir layout, the path identifies the owning
    # package even when another crate gives its integration test the same name.
    if (os.environ.get("TWO_COV_SKIP_MEMBER_MODERATION_DB") == "1"
            and "--ignored" in flags
            and re.search(r"(?:^|/)build/two-bot-core/[0-9a-f]{16}/out/"
                          r"member_moderation_db-[0-9a-f]{16}\Z", argv[0])):
        print(f"{label}: reserved for a dedicated coverage leg", flush=True)
        return 0
    command = [*shlex.split(os.environ.get(INNER_RUNNER_ENV, "")), argv[0]]
    raw = os.environ.get(PARTITION_ENV, "")
    if not raw:
        os.execvp(command[0], [*command, *argv[1:]])
    try:
        index, count = parse_partition(raw)
        inventory = os.environ.get(INVENTORY_ENV, "")
        if not inventory:
            raise ValueError(f"{INVENTORY_ENV} must name the inventory file")
        final, names, chosen = plan(command, argv[1:], index, count)
        expected = runnable(final, chosen, flags) if final else []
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
