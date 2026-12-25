#!/usr/bin/env python3
"""Replay known CI failures against the jobs in the checked-out ci.yml.

replay.py routes: require that each failure's pull request still runs the job that caught it. It
says so when the changed files are an estimate. `lint` runs whatever changed, as in CI, so it needs
no list. For another job, a failure without a list is UNKNOWN and counts as missed.
replay.py workflow <candidate commit> <output.yml> [job] [commit]...: write a workflow that
checks out each failing commit in known-failures.json, adds the candidate's CI files and runs
the job that must catch it, with the steps ci.yml has now. Two differences: every step runs even
after an earlier one failed, because an old commit can lack the script of a newer step, and no
file is removed, because the input lists fit the files today's tests read.
replay.py check <run id> [run id]: require each original failure in the logs of its last job.
"""

from concurrent.futures import ThreadPoolExecutor
import copy
import json
from pathlib import Path
import re
import subprocess
import sys

from history import affects, changed

FAILURES = json.loads(Path(__file__).with_name("known-failures.json").read_text())
REPOSITORY = "TogetherWeOwn/two-bot-next"
CI_FILES = ".github/actions/ci-inputs .github/ci-inputs scripts/ci/side_by_side.py scripts/ci/share_test_programs.py"


def workflow(candidate, output, only=None, *commits):
    from ruamel.yaml import YAML
    yaml = YAML()
    yaml.width = 4096
    ci = yaml.load(Path(".github/workflows/ci.yml"))
    jobs = {}
    for name in [only] if only else ("lint", "rust", "test"):
        job = copy.deepcopy(ci["jobs"][name])
        job.pop("needs", None)
        job.pop("if", None)
        job["runs-on"] = "ubuntu-latest"
        job["name"] = f"{name} ${{{{ matrix.commit }}}}"
        job["strategy"] = {"fail-fast": False, "max-parallel": 3, "matrix": {
            "commit": [f["commit"] for f in FAILURES if f["job"] == name
                       and (not commits or f["commit"].startswith(commits))]}}
        checkout = next(s for s in job["steps"] if str(s.get("uses", "")).startswith("actions/checkout"))
        checkout["with"].update({"ref": "${{ matrix.commit }}", "fetch-depth": 2})
        overlay = {"name": "Add the candidate's CI files", "shell": "bash", "env": {"CANDIDATE": candidate}, "run":
                   "git config --global --add safe.directory \"$GITHUB_WORKSPACE\"\n"
                   "command -v python3 || (apt-get update -qq && apt-get install -y -qq python3 >/dev/null)\n"
                   f"git fetch -q --depth 1 https://github.com/{REPOSITORY} \"$CANDIDATE\"\n"
                   f"git checkout -q \"$CANDIDATE\" -- {CI_FILES}\n"}
        if name != "lint":
            job["steps"].insert(job["steps"].index(checkout) + 1, overlay)
        for step in job["steps"]:
            step.setdefault("if", "${{ !cancelled() }}")
        jobs[name] = job
    with open(output, "w") as file:
        yaml.dump({"name": "replay-3468", "on": {"push": {"branches": ["experiment/ci-time-3468-replay"]}},
                   "permissions": {"contents": "read"}, "jobs": jobs}, file)


def api(path):
    result = subprocess.run(["gh", "api", "--allow-escape-sequences", f"repos/{REPOSITORY}/{path}"],
                            capture_output=True, text=True, errors="replace")
    return result.stdout if result.returncode == 0 else ""


def routes():
    missed = 0
    with ThreadPoolExecutor(6) as pool:
        found = list(pool.map(lambda failure: changed(failure["was"][0]["run"], failure["commit"]), FAILURES))
    for failure, (paths, source) in zip(FAILURES, found):
        runs = failure["job"] == "lint" or paths is not None and affects(paths, "rust")
        missed += not runs
        print(f"{'runs' if runs else 'SKIPPED' if paths is not None else 'UNKNOWN'} {failure['job']} for "
              f"{failure['commit'][:9]}, {'?' if paths is None else len(paths)} changed files, {source}")
    return 1 if missed else 0


def check(*runs):
    jobs = {}
    for run in runs:
        for job in json.loads(api(f"actions/runs/{run}/jobs?per_page=100"))["jobs"]:
            if job["conclusion"] in ("success", "failure"):
                jobs[job["name"]] = job
    missed = 0
    for failure in FAILURES:
        name = f"{failure['job']} {failure['commit']}"
        job = jobs.get(name)
        if not job:
            missed += 1
            print(f"NOT RUN {name}")
            continue
        log = re.sub(r"\x1b\[[0-9;]*m", "", api(f"actions/jobs/{job['id']}/logs"))
        absent = [text for text in failure["evidence"] if text not in log]
        steps = [step["name"] for step in job["steps"] if step["conclusion"] == "failure"]
        caught = job["conclusion"] == "failure" and not absent
        missed += not caught
        print(f"{'caught' if caught else 'MISSED'} {failure['job']} {failure['commit'][:9]}, failed: {'; '.join(steps)}"
              + (f", not in the log: {absent}" if absent else ""))
    print(f"{len(FAILURES) - missed} of {len(FAILURES)} known failures caught")
    return 1 if missed else 0


if __name__ == "__main__":
    sys.exit({"workflow": workflow, "check": check, "routes": routes}[sys.argv[1]](*sys.argv[2:]))
