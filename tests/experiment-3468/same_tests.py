#!/usr/bin/env python3
"""Compare the tests that two CI runs' `Test` jobs ran: same_tests.py <old run> <new run>.

The new job moves test files into a shared program, which puts the file's name before the
test's. So this compares each test's own path, with how often it ran and with what result.
"""

from collections import Counter
import json
import re
import sys

from replay import api


def results(run):
    jobs = json.loads(api(f"actions/runs/{run}/jobs?per_page=100"))["jobs"]
    job = next(job for job in jobs if job["name"] == "Test")
    log = re.sub(r"\x1b\[[0-9;]*m", "", api(f"actions/jobs/{job['id']}/logs"))
    summaries = re.findall(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored", log)
    passed, failed, ignored = (sum(map(int, column)) for column in zip(*summaries))
    print(f"run {run}: {passed} passed, {failed} failed, {ignored} ignored, {len(summaries)} programs")
    return Counter((name.split("::")[-1], result) for name, result in
                   re.findall(r"(?m)^\S+ test (\S+)(?: - should panic)? \.\.\. (ok|ignored|FAILED)", log))


old, new = (results(run) for run in sys.argv[1:])
for label, extra in (("only in the old run", old - new), ("only in the new run", new - old)):
    print(f"{label}: {sum(extra.values())}")
    for (name, result), count in sorted(extra.items())[:40]:
        print(f"  {count} x {name} {result}")
sys.exit(old != new)
