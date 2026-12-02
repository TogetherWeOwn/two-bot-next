#!/usr/bin/env python3
"""Run one unittest discovery across worker processes (fail-closed).

The source-level CI gate suite runs in the `check` lane. Run in one process it
took ~9 minutes, most of it in the single WorkflowTests class. This script
discovers the suite once and deals individual test ids round-robin to
``--jobs`` worker processes. Each worker runs ``python3 -m unittest -v <ids>``
from the current directory, with the start directory on ``PYTHONPATH`` as
discovery would set it. The run fails when discovery reports an import error,
when no tests are found, when any worker fails, or when a worker's
``Ran N tests`` line does not match the number of ids it was given.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

# Fail rather than hang the lane; the workflow step has its own timeout too.
WORKER_TIMEOUT_SECONDS = 1500


def test_ids(suite):
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            yield from test_ids(item)
        else:
            yield item.id()


def discover(start, pattern, exclude):
    loader = unittest.TestLoader()
    suite = loader.discover(start, pattern=pattern, top_level_dir=start)
    if loader.errors:
        raise ValueError("test discovery failed:\n" + "\n".join(loader.errors))
    ids = [test_id for test_id in test_ids(suite)
           if test_id.split(".", 1)[0] not in exclude]
    # Import failures surface as synthetic _FailedTest cases; never drop them.
    if any(test_id.startswith("unittest.loader.") for test_id in ids):
        raise ValueError("test discovery produced failed imports")
    if not ids:
        raise ValueError("no tests discovered")
    if len(ids) != len(set(ids)):
        raise ValueError("duplicate test ids in discovery")
    return ids


def deal(ids, jobs):
    return [ids[index::jobs] for index in range(jobs) if ids[index::jobs]]


def run_worker(index, ids, start, scratch):
    log = Path(scratch, f"worker-{index}.log")
    env = dict(os.environ)
    env["PYTHONPATH"] = os.pathsep.join(
        [str(Path(start).resolve())] + ([env["PYTHONPATH"]] if env.get("PYTHONPATH") else []))
    with log.open("w") as out:
        try:
            code = subprocess.run([sys.executable, "-m", "unittest", "-v", *ids], env=env, stdout=out, stderr=subprocess.STDOUT,
                                  timeout=WORKER_TIMEOUT_SECONDS).returncode
        except subprocess.TimeoutExpired:
            out.write(f"\nworker timed out after {WORKER_TIMEOUT_SECONDS}s\n")
            code = 124
    text = log.read_text(errors="replace")
    ran = re.findall(r"^Ran (\d+) tests? in ", text, re.MULTILINE)
    if code == 0 and ran != [str(len(ids))]:
        text += f"\nworker ran {ran} tests, expected {len(ids)}\n"
        code = 1
    return index, code, len(ids), text


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-s", "--start", required=True)
    parser.add_argument("-p", "--pattern", default="test_*.py")
    parser.add_argument("-j", "--jobs", type=int, default=os.cpu_count() or 1)
    parser.add_argument("--exclude-module", action="append", default=[],
                        help="top-level test module to leave out (repeatable)")
    args = parser.parse_args(argv)
    if args.jobs < 1:
        parser.error("--jobs must be at least 1")
    # Match `python3 -m unittest discover`, which also puts the current
    # directory on sys.path: some suites import `scripts.ci.<module>`.
    sys.path.insert(0, os.getcwd())
    try:
        ids = discover(args.start, args.pattern, set(args.exclude_module))
    except (ImportError, ValueError) as error:
        print(f"::error::{error}", flush=True)
        return 1
    groups = deal(ids, args.jobs)
    print(f"{len(ids)} tests in {len(groups)} workers", flush=True)
    failed = []
    with tempfile.TemporaryDirectory(prefix="unittest-workers-") as scratch:
        with ThreadPoolExecutor(max_workers=len(groups)) as pool:
            results = list(pool.map(lambda item: run_worker(item[0], item[1], args.start, scratch),
                                    enumerate(groups)))
    for index, code, count, text in results:
        print(f"::group::worker {index}: {count} tests, exit {code}", flush=True)
        sys.stdout.write(text)
        print("::endgroup::", flush=True)
        if code:
            failed.append(index)
    if failed:
        for index in failed:
            # Repeat the failing worker's tail outside its collapsed group.
            print(f"::error::unittest worker {index} failed", flush=True)
            print(results[index][3][-6000:], flush=True)
        return 1
    print(f"all {len(ids)} tests passed", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
