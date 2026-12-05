#!/usr/bin/env python3
"""Run one unittest discovery across worker processes (fail-closed).

The source-level CI gate suite runs in the `check` lane. Run in one process it
took ~9 minutes, most of it in the single WorkflowTests class. This script
discovers the suite and starts ``--jobs`` workers. Each worker repeats the same
discovery, so ``load_tests`` hooks and parameterized instances survive. It
checks that its discovered id list matches the parent's, then runs every
``jobs``-th test object starting at its index. The run fails when discovery
reports an import error, when no tests are found, when a worker discovers a
different suite, when any worker fails, or when a worker exits without the
receipt it writes after all of its dealt tests ran and passed.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

# Fail rather than hang the lane; the workflow step has its own timeout too.
WORKER_TIMEOUT_SECONDS = 1500
# Keep at most this much of each worker's log in memory (its tail).
LOG_TAIL_BYTES = 8 * 1024 * 1024


def flatten(suite, custom):
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            if type(item) is not unittest.TestSuite:
                custom.append(item)
            yield from flatten(item, custom)
        else:
            yield item


def discover(start, pattern, exclude):
    """Return (kept module suites, tests, digest of their ids, custom suite?)."""
    loader = unittest.TestLoader()
    suite = loader.discover(start, pattern=pattern, top_level_dir=start)
    if loader.errors:
        raise ValueError("test discovery failed:\n" + "\n".join(loader.errors))
    # Discovery yields one suite per module; leave excluded modules out whole.
    kept = unittest.TestSuite(module for module in suite if not any(
        test.id().split(".", 1)[0] in exclude for test in flatten(module, [])))
    custom = []
    tests = list(flatten(kept, custom))
    # Import failures surface as synthetic _FailedTest cases; never drop them.
    # A module that raises SkipTest at import becomes a ModuleSkipped case that
    # reports one skip, so it is kept and counted like any other test.
    if any(test.id().startswith("unittest.loader.") and not test.id().startswith("unittest.loader.ModuleSkipped.")
           for test in tests):
        raise ValueError("test discovery produced failed imports")
    if not tests:
        raise ValueError("no tests discovered")
    # The digest also binds whether a custom suite exists, so a worker whose
    # discovery differs in that way refuses to run.
    digest = hashlib.sha256("\n".join([f"custom={bool(custom)}", *(test.id() for test in tests)]).encode()).hexdigest()
    return kept, tests, digest, bool(custom)


def unit_key(position, test):
    """Tests that share fixtures stay together: a module with module-level
    fixtures, else a class with class-level setup or teardown."""
    cls = type(test)
    module = sys.modules.get(cls.__module__)
    if hasattr(module, "setUpModule") or hasattr(module, "tearDownModule"):
        return ("module", cls.__module__)
    if any(name in vars(base) for base in cls.__mro__[:cls.__mro__.index(unittest.TestCase)]
           for name in ("setUpClass", "tearDownClass")):  # any override, static or class
        return ("class", cls.__module__, cls.__qualname__)
    return ("test", position)


def deal(tests, jobs):
    """Deterministic bins of whole fixture units, each unit to the lightest bin.

    Returns min(jobs, units) non-empty bins in discovery order, so a worker
    that recomputes it with the parent's bin count gets the same bins."""
    units = {}
    for position, test in enumerate(tests):
        units.setdefault(unit_key(position, test), []).append(position)
    bins = [[] for _ in range(min(jobs, len(units)))]
    for positions in units.values():
        min(bins, key=len).extend(positions)
    return [[tests[position] for position in sorted(group)] for group in bins]


def fixture_skipped(result, tests):
    """Count dealt tests that a setUpClass or setUpModule SkipTest never started.

    unittest reports that skip once, on a holder named after the fixture, and
    never calls startTest for the tests behind it, so testsRun leaves them out."""
    holders = {str(test) for test, _ in result.skipped if type(test).__name__ == "_ErrorHolder"}
    return sum(1 for test in tests
               if f"setUpClass ({type(test).__module__}.{type(test).__qualname__})" in holders
               or f"setUpModule ({type(test).__module__})" in holders)


def run_worker_tests(args):
    """Worker mode: rediscover, verify the suite, run this worker's share."""
    kept, tests, digest, _ = discover(args.start, args.pattern, set(args.exclude_module))
    if digest != args.expect:
        raise ValueError("worker discovered a different suite than the parent")
    # A single worker runs the discovered suites as they are, so a custom
    # TestSuite.run() (from load_tests) keeps its behavior.
    mine = tests if args.jobs == 1 else deal(tests, args.jobs)[args.worker]
    suite = kept if args.jobs == 1 else unittest.TestSuite(mine)
    result = unittest.TextTestRunner(stream=sys.stdout, verbosity=2 if args.verbose else 0).run(suite)
    accounted = result.testsRun + fixture_skipped(result, mine)
    if accounted != len(mine):
        print(f"worker ran {accounted} tests, expected {len(mine)}", flush=True)
        return 1
    if not result.wasSuccessful():
        return 1
    # Written only after the whole share ran and passed: an early exit with
    # status 0 leaves no receipt, so the parent fails the run.
    Path(args.receipt).write_text(f"{accounted}\n")
    return 0


def run_worker(index, count, command, scratch):
    log, receipt = Path(scratch, f"worker-{index}.log"), Path(scratch, f"worker-{index}.receipt")
    with log.open("w") as out:
        try:
            code = subprocess.run(command + ["--worker", str(index), "--receipt", str(receipt)],
                                  stdout=out, stderr=subprocess.STDOUT,
                                  timeout=WORKER_TIMEOUT_SECONDS).returncode
        except subprocess.TimeoutExpired:
            out.write(f"\nworker timed out after {WORKER_TIMEOUT_SECONDS}s\n")
            code = 124
    with log.open("rb") as stream:
        stream.seek(max(0, log.stat().st_size - LOG_TAIL_BYTES))
        text = stream.read().decode(errors="replace")
    ran = receipt.read_text() if receipt.exists() else "no receipt"
    if code == 0 and ran != f"{count}\n":
        text += f"\nworker receipt {ran.strip()!r}, expected {count} passed tests\n"
        code = 1
    return index, code, count, text


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-s", "--start", required=True)
    parser.add_argument("-p", "--pattern", default="test_*.py")
    parser.add_argument("-j", "--jobs", type=int, default=os.cpu_count() or 1)
    parser.add_argument("--exclude-module", action="append", default=[],
                        help="top-level test module to leave out (repeatable)")
    parser.add_argument("-v", "--verbose", action="store_true", help="show individual tests and worker logs")
    parser.add_argument("--worker", type=int, help=argparse.SUPPRESS)
    parser.add_argument("--expect", help=argparse.SUPPRESS)
    parser.add_argument("--receipt", help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    if args.jobs < 1:
        parser.error("--jobs must be at least 1")
    # Match `python3 -m unittest discover`, which also puts the current
    # directory on sys.path: some suites import `scripts.ci.<module>`.
    sys.path.insert(0, os.getcwd())
    try:
        if args.worker is not None:
            return run_worker_tests(args)
        _, tests, digest, custom = discover(args.start, args.pattern, set(args.exclude_module))
    except (ImportError, ValueError) as error:
        print(f"::error::{error}", flush=True)
        return 1
    if custom and args.verbose:
        print("a load_tests hook returned a custom TestSuite; running in one worker", flush=True)
    groups = deal(tests, 1 if custom else args.jobs)
    jobs = len(groups)
    command = [sys.executable, str(Path(__file__).resolve()), "-s", args.start, "-p", args.pattern,
               "-j", str(jobs), "--expect", digest]
    for module in args.exclude_module:
        command += ["--exclude-module", module]
    if args.verbose:
        command.append("--verbose")
        print(f"{len(tests)} tests in {jobs} workers", flush=True)
    with tempfile.TemporaryDirectory(prefix="unittest-workers-") as scratch:
        with ThreadPoolExecutor(max_workers=jobs) as pool:
            results = list(pool.map(lambda item: run_worker(item[0], len(item[1]), command, scratch),
                                    enumerate(groups)))
    failed = [index for index, code, _, _ in results if code]
    if failed:
        workers = ", ".join(str(index) for index in failed)
        print(f"::error::unittest worker failure ({len(failed)}/{jobs} workers: {workers})", flush=True)
    else:
        print(f"all {len(tests)} tests passed", flush=True)
    for index, code, count, log in results:
        if code or args.verbose:
            print(f"::group::worker {index}: {count} tests, exit {code}", flush=True)
            print(log.rstrip("\n"), flush=True)
            print("::endgroup::", flush=True)
    return int(bool(failed))


if __name__ == "__main__":
    raise SystemExit(main())
