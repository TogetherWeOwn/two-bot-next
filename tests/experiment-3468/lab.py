#!/usr/bin/env python3
"""Write a workflow that runs CI jobs from a ci.yml on a lab branch, outside any pull request.

lab.py jobs  [--jobs rust,test] [--rounds N]  time single jobs, each round on its own runner
lab.py whole                                  run the whole workflow, treating the last
                                              commit as the pull request's change

--ci PATH      the ci.yml to copy (default: the checked-out one)
--save-cache   let round 1 store the Cargo cache, so a later push measures a warm run
--cold NAME    look for caches under a name that has none
--audit        only with `jobs`: keep the whole checkout and list every tracked file a job
               read that a pull request removes, so it shows up even if a test tolerates its absence
--as push      treat the run as a push to main instead of a pull request
The result goes to .github/workflows/lab-3468.yml. For a pull request, `whole` also edits the
routing action. Nothing is deployed or published.
"""

import argparse
import copy
from pathlib import Path
import re

from ruamel.yaml import YAML

BRANCH = "experiment/ci-time-3468-lab"
OUTPUT = ".github/workflows/lab-3468.yml"
FORGET_READS = "git ls-files -z | xargs -0 touch -a -d 2001-01-01"
NARROW = "Remove files this job does not read"
SHOW_READS = """
removed=$(mktemp)
grep -v '^#' ".github/ci-inputs/not-$LIST.txt" | xargs -d '\\n' git ls-files -- | sort > "$removed"
git ls-files -z | xargs -0 stat --format '%X %n' 2>/dev/null | awk '$1 > 1000000000' | cut -d' ' -f2- | sort > "$removed.read"
echo "$(wc -l < "$removed.read") tracked files read"
comm -12 "$removed" "$removed.read" | sed 's/^/READ BUT REMOVED: /'
"""


def adjust(step, options, save):
    uses, given = str(step.get("uses", "")), step.get("with", {})
    if uses.startswith("Swatinem/rust-cache"):
        given["save-if"] = save
        if options.cold:
            given["prefix-key"] = options.cold
    if uses.startswith("docker/build-push-action"):
        given["cache-to"] = ""
        if options.cold:
            given["cache-from"] = ""
    if step.get("id") == "npm-cache" and options.cold:
        given.update({"key": options.cold, "restore-keys": options.cold})
    if step.get("id") == "rsvp_reply_capture" or step.get("name") == NARROW and options.event == "pull_request":
        step.pop("if")
    if step.get("id") == "cache_scope":
        step["env"].update({"CACHE_EVENT": "pull_request", "CACHE_BASE_REF": "main"})
    if "BASE_SHA" in step.get("env", {}):
        step["env"]["BASE_SHA"] = "HEAD^1"


def single(ci, options):
    jobs = {}
    for name in options.jobs.split(","):
        job = copy.deepcopy(ci["jobs"][name])
        for key in ("needs", "if"):
            job.pop(key, None)
        job["name"] = f"{name} ${{{{ matrix.round }}}}"
        job["runs-on"] = "ubuntu-latest"
        job["strategy"] = {"fail-fast": False, "matrix": {"round": list(range(1, options.rounds + 1))}}
        kept = None
        for step in job["steps"]:
            adjust(step, options, "${{ matrix.round == 1 }}" if options.save_cache else False)
            if options.audit and step.get("name") == NARROW:
                kept = step["run"].split()[-1]
                step.update({"name": "Forget earlier reads", "run": FORGET_READS})
                step.pop("if", None)
        if kept:
            job["steps"].append({"name": "Files read that a pull request removes", "if": "always()", "shell": "bash",
                                 "env": {"LIST": kept}, "run": SHOW_READS})
        jobs[name] = job
    return jobs


def whole(ci, options):
    for action in Path(".github/actions").glob("ci-*/action.yml") if options.event == "pull_request" else []:
        text = re.sub(r"\$\{\{ github\.event_name \}\}", "pull_request", action.read_text())
        action.write_text(text)
    for job in ci["jobs"].values():
        for step in job["steps"]:
            adjust(step, options, options.save_cache)
    return ci["jobs"]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("mode", choices=["jobs", "whole"])
    parser.add_argument("--ci", default=".github/workflows/ci.yml")
    parser.add_argument("--jobs", default="rust,test")
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--save-cache", action="store_true")
    parser.add_argument("--cold")
    parser.add_argument("--audit", action="store_true")
    parser.add_argument("--as", dest="event", choices=["pull_request", "push"], default="pull_request")
    options = parser.parse_args()
    if options.audit and options.mode == "whole":
        parser.error("--audit works only with jobs")
    yaml = YAML()
    yaml.width = 4096
    ci = yaml.load(Path(options.ci))
    jobs = single(ci, options) if options.mode == "jobs" else whole(ci, options)
    with open(OUTPUT, "w") as file:
        yaml.dump({"name": "lab-3468", "on": {"push": {"branches": [BRANCH]}},
                   "permissions": {"contents": "read"}, "jobs": jobs}, file)


if __name__ == "__main__":
    main()
