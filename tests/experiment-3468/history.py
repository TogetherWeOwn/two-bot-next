#!/usr/bin/env python3
"""Collect CI runs from GitHub and summarise elapsed time and runner time.

history.py collect --limit 150 --out runs.json   the newest finished ci.yml runs
history.py collect --run ID [--run ID] --out f   every attempt of named runs, any workflow
history.py paths runs.json                       add the files each pull request's run saw as changed,
                                                 and say which lists are estimates or unknown
history.py summary runs.json [--event push]      elapsed, runner time, jobs and slowest steps
history.py kinds runs.json                       the same totals, split by what a change touches
history.py table runs.json                       one line per run, tab separated

Elapsed is from the run's creation to its last job's end, so waiting for a runner counts.
Runner time is the sum of its jobs, before GitHub rounds each job up to a minute.
`paths` fetches the commits it compares from origin.
"""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import tempfile

REPO = "TogetherWeOwn/two-bot-next"
ROOT = Path(__file__).resolve().parents[2]
GIT = ["git", "-C", str(ROOT)]
TESTED = "the merge the run tested"
UNKNOWN = "unknown, no longer on GitHub"


def gh(path):
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{REPO}/{path}"], text=True))


def seconds(start, end):
    if not start or not end:
        return None
    parse = lambda value: datetime.fromisoformat(value.replace("Z", "+00:00"))
    return (parse(end) - parse(start)).total_seconds()


def attempts(run):
    for number in range(1, run["run_attempt"] + 1):
        attempt = gh(f"actions/runs/{run['id']}/attempts/{number}")
        jobs = gh(f"actions/runs/{run['id']}/attempts/{number}/jobs?per_page=100")["jobs"]
        yield {
            "id": run["id"], "attempt": number, "event": run["event"], "head": run["head_sha"],
            "message": run["head_commit"]["message"].split("\n")[0],
            "conclusion": attempt["conclusion"], "created": attempt["run_started_at"],
            "jobs": [{
                "name": job["name"], "conclusion": job["conclusion"], "created": job["created_at"],
                "started": job["started_at"], "completed": job["completed_at"],
                "steps": {step["name"]: seconds(step["started_at"], step["completed_at"])
                          for step in job.get("steps") or [] if step["conclusion"] == "success"},
            } for job in jobs if job["conclusion"] in ("success", "failure") and job.get("steps")],
        }


def collect(options):
    if options.run:
        runs = [gh(f"actions/runs/{number}") for number in options.run]
    else:
        runs = []
        for page in range(1, options.limit // 100 + 2):
            runs += gh(f"actions/workflows/ci.yml/runs?status=completed&per_page=100&page={page}")["workflow_runs"]
        runs = runs[:options.limit]
    with ThreadPoolExecutor(6) as pool:
        found = [attempt for group in pool.map(lambda run: list(attempts(run)), runs) for attempt in group]
    Path(options.out).write_text(json.dumps(found, indent=1) + "\n")


def command(*words, gone):
    """The output of a command, or None when its error says that GitHub no longer has the thing."""
    done = subprocess.run(words, capture_output=True, text=True, errors="replace")
    if done.returncode and not re.search(gone, done.stderr):
        raise RuntimeError(f"{' '.join(words)}: {done.stderr}")
    return None if done.returncode else done.stdout


def tested_merge(run):
    """The merge commit that a pull request's run checked out, from its log."""
    job = next((job for job in gh(f"actions/runs/{run}/jobs?per_page=100")["jobs"] if job["name"] == "Changes"), None)
    log = job and command("gh", "api", "--allow-escape-sequences", f"repos/{REPO}/actions/jobs/{job['id']}/logs",
                          gone=r"HTTP (404|410)")
    found = re.search(r"\+([0-9a-f]{40}):refs/remotes/pull/\d+/merge", log or "")
    return found and found[1]


def fetched(*commits):
    return command(*GIT, "fetch", "-q", "--no-tags", "--no-write-fetch-head", "origin", *commits,
                   gone="not our ref") is not None


def difference(*commits):
    """The paths as CI's inputs.sh lists them. GitHub's own lists stop at a page or at 300 files."""
    names = subprocess.check_output([*GIT, "diff", "--name-only", "--no-renames", "-z", *commits], text=True)
    return names.split("\0")[:-1]


def changed(run, head):
    """The paths that a pull request's run saw as changed, and where that list comes from.

    CI compares the merge commit it tests with that commit's first parent, so this does too. When the
    log or the merge is gone, the list is an estimate: what head changed since it left the base that
    its pull request has now. GitHub names no pull request for a commit that a later push replaced.
    Then the estimate uses main, because every pull request in this experiment was based on it.
    When GitHub no longer has the commit either, there is no list. Any other error stops the tool.
    """
    merge = tested_merge(run)
    if merge and fetched(merge):
        return difference(f"{merge}^1", merge), TESTED
    answer = command("gh", "api", f"repos/{REPO}/commits/{head}/pulls",
                     gone=rf"No commit found for SHA: {head} \(HTTP 422\)")
    if answer is None:
        return None, UNKNOWN
    pulls = json.loads(answer)
    base, name = (pulls[0]["base"]["sha"], "its pull request's current base") if pulls else (gh("commits/main")["sha"], "main")
    if fetched(base, head):
        return difference(f"{base}...{head}"), f"estimate from {name}"
    return None, UNKNOWN


def add_paths(options):
    runs = json.loads(Path(options.file).read_text())
    heads = {run["id"]: run["head"] for run in runs if run["event"] == "pull_request"}
    with ThreadPoolExecutor(6) as pool:
        found = dict(zip(heads, pool.map(changed, heads, heads.values())))
    for run in runs:
        if run["id"] in found:
            run["paths"], run["paths_from"] = found[run["id"]]
    Path(options.file).write_text(json.dumps(runs, indent=1) + "\n")
    for source, count in Counter(source for _, source in found.values()).most_common():
        named = "" if source == TESTED else ": " + " ".join(str(run) for run in found if found[run][1] == source)
        print(f"{count} of {len(found)} pull request runs, {source}{named}")


def totals(run):
    jobs = run["jobs"]
    return (seconds(run["created"], max(job["completed"] for job in jobs)),
            sum(seconds(job["started"], job["completed"]) for job in jobs))


def spread(values):
    values = [value for value in values if value is not None]
    return (f"n={len(values)} median {statistics.median(values):.0f} s ({min(values):.0f} to {max(values):.0f})"
            if values else "n=0")


def show(label, runs):
    results = [totals(run) for run in runs]
    print(f"{label}\n  elapsed      {spread([e for e, _ in results])}\n  runner time  {spread([r for _, r in results])}")


def successes(options):
    runs = json.loads(Path(options.file).read_text())
    return [run for run in runs if run["conclusion"] in ("success", *options.also) and options.event in (None, run["event"])
            and (options.all_attempts or run["attempt"] == 1)]


def summary(options):
    runs = successes(options)
    show("successful runs", runs)
    jobs, steps = {}, {}
    for run in runs:
        for job in run["jobs"]:
            jobs.setdefault(job["name"], []).append(job)
            for step, took in job["steps"].items():
                steps.setdefault((job["name"], step), []).append(took)
    print("jobs, and the wait for a runner")
    for name, found in jobs.items():
        took = spread([seconds(job["started"], job["completed"]) for job in found])
        print(f"  {name:22} {took:42} wait {spread([seconds(job['created'], job['started']) for job in found])}")
    print("slowest steps")
    ranked = sorted(steps.items(), key=lambda item: -statistics.median([v or 0 for v in item[1]]))
    for (job, step), took in ranked[:options.top]:
        print(f"  {job:20} {step[:60]:60} {spread(took)}")


def affects(paths, job):
    """Whether the input lists run this job for these paths, matched by git in a made-up index."""
    specs = [line for line in (ROOT / f".github/ci-inputs/not-{job}.txt").read_text().splitlines() if not line.startswith("#")]
    with tempfile.TemporaryDirectory() as folder:
        git = lambda *command, **options: subprocess.run(
            ["git", "-C", str(ROOT), *command], check=True, capture_output=True, text=True,
            env=os.environ | {"GIT_INDEX_FILE": f"{folder}/index"}, **options).stdout
        git("update-index", "-z", "--index-info", input="".join(f"100644 {'1' * 40} 0\t{path}\0" for path in paths))
        unread = git("ls-files", "-z", "--", *specs)
    return len(set(paths)) != unread.count("\0")


def kind(run):
    if run.get("paths") is None:
        return run.get("paths_from")
    return next((text for job, text in (("image", "can change the image"), ("rust", "Rust jobs only"))
                 if affects(run["paths"], job)), "neither")


def kinds(options):
    groups = {}
    for run in successes(options):
        if run["event"] == "pull_request":
            groups.setdefault(kind(run) or "unknown, run `paths` first", []).append(run)
    for name, runs in sorted(groups.items()):
        estimates = sum(run.get("paths_from", "").startswith("estimate") for run in runs)
        show(name + (f" ({estimates} of {len(runs)} from estimated paths)" if estimates else ""), runs)


def table(options):
    runs = successes(options)
    names = sorted({job["name"] for run in runs for job in run["jobs"]})
    print("run", "event", "change", "elapsed s", "runner s", *names, sep="\t")
    for run in runs:
        took = {job["name"]: seconds(job["started"], job["completed"]) for job in run["jobs"]}
        what = kind(run) or run["message"]
        print(run["id"], run["event"], what if run["event"] == "pull_request" or what.startswith("lab") else "",
              *(f"{value:.0f}" for value in totals(run)),
              *(f"{took[name]:.0f}" if name in took else "" for name in names), sep="\t")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=["collect", "paths", "summary", "kinds", "table"])
    parser.add_argument("file", nargs="?")
    parser.add_argument("--limit", type=int, default=150)
    parser.add_argument("--run", action="append")
    parser.add_argument("--out")
    parser.add_argument("--event")
    parser.add_argument("--all-attempts", action="store_true")
    parser.add_argument("--also", action="append", default=[], help="another conclusion to include")
    parser.add_argument("--top", type=int, default=25)
    options = parser.parse_args()
    {"collect": collect, "paths": add_paths, "summary": summary, "kinds": kinds, "table": table}[options.command](options)


if __name__ == "__main__":
    main()
