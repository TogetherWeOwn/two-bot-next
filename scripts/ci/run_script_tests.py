#!/usr/bin/env python3
"""Run every Python and Node test file under scripts/, wrangler/scripts/ and tests/.

Opt a file out with a `ci-skip: <reason>; expires YYYY-MM-DD` comment line.
"""

import argparse
import concurrent.futures
import datetime
import os
import re
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ROOTS = ("scripts/", "wrangler/scripts/", "tests/")
TEST_NAME = re.compile(r"^test[_-][A-Za-z0-9_.-]*\.(py|mjs)$")
SKIP = re.compile(r"^\s*(?:#|//)\s*ci-skip:\s*(.+?);\s*expires\s+(\d{4}-\d{2}-\d{2})\s*$", re.M)
TIMEOUT_SECONDS = 300
LOAD_AS_MODULE = """
import importlib.util, os, sys, unittest
sys.path.insert(0, os.path.dirname(sys.argv[1]))
spec = importlib.util.spec_from_file_location("script_test", sys.argv[1])
module = importlib.util.module_from_spec(spec)
sys.modules["script_test"] = module
spec.loader.exec_module(module)
suite = unittest.defaultTestLoader.loadTestsFromModule(module)
if suite.countTestCases() == 0:
    sys.exit(f"{sys.argv[1]}: no tests found")
sys.exit(0 if unittest.TextTestRunner(verbosity=1).run(suite).wasSuccessful() else 1)
"""


def discover():
    tracked = subprocess.run(
        ["git", "ls-files", "--", *ROOTS], cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout.split()
    return sorted(p for p in tracked if TEST_NAME.match(Path(p).name))


def command(path):
    target = ROOT / path
    if path.endswith(".mjs"):
        return ["node", "--test", str(target)]
    if "__main__" in target.read_text():
        return [sys.executable, str(target)]
    return [sys.executable, "-c", LOAD_AS_MODULE, str(target)]


def working_directory(path):
    return ROOT / "wrangler" if path.startswith("wrangler/") else ROOT


def run(path):
    start = time.monotonic()
    try:
        done = subprocess.run(
            command(path), cwd=working_directory(path), capture_output=True, text=True,
            timeout=TIMEOUT_SECONDS, env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
            check=False,
        )
        return path, done.returncode, done.stdout + done.stderr, time.monotonic() - start
    except subprocess.TimeoutExpired:
        return path, 124, f"timed out after {TIMEOUT_SECONDS}s", time.monotonic() - start


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--list", action="store_true", help="print what would run and exit")
    args = parser.parse_args(argv)

    today = datetime.datetime.now(datetime.timezone.utc).date()
    runnable, failures = [], []
    for path in discover():
        skip = SKIP.search((ROOT / path).read_text())
        if skip is None:
            runnable.append(path)
            continue
        reason, expires = skip.group(1), datetime.date.fromisoformat(skip.group(2))
        if expires < today:
            failures.append(f"{path}: ci-skip expired on {expires} ({reason}). Fix the test or delete it.")
        else:
            print(f"skip  {path}  ({reason}; expires {expires})")

    if args.list:
        print("\n".join(runnable))
        return 0

    passed = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        for path, code, output, seconds in pool.map(run, runnable):
            print(f"{'ok' if code == 0 else 'FAIL':4}  {path}  {seconds:.1f}s")
            if code == 0:
                passed += 1
            else:
                failures.append(f"{path}: exit {code}\n{output[-4000:]}")

    print(f"{passed} passed, {len(failures)} failed")
    for failure in failures:
        print(f"\n--- {failure}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
