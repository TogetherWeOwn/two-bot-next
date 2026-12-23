#!/usr/bin/env python3
"""Collect CI runs from GitHub and summarise elapsed time and runner time.

history.py collect --limit 150 --out runs.json   the newest finished ci.yml runs
history.py collect --run ID [--run ID] --out f   every attempt of named runs, any workflow
history.py paths runs.json                       add the files each pull request changed
history.py summary runs.json [--event push]      elapsed, runner time, jobs and slowest steps
history.py kinds runs.json                       the same totals, split by what a change touches
history.py table runs.json                       one line per run, tab separated

Elapsed is from the run's creation to its last job's end, so waiting for a runner counts.
Runner time is the sum of its jobs, before GitHub rounds each job up to a minute.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime
import fnmatch
import json
from pathlib import Path
import statistics
import subprocess

REPO = "TogetherWeOwn/two-bot-next"
LISTS = Path(__file__).resolve().parents[2] / ".github/ci-inputs"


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


def add_paths(options):
    runs = json.loads(Path(options.file).read_text())

    def changed(head):
        pulls = gh(f"commits/{head}/pulls")
        return head, [file["filename"] for file in gh(f"pulls/{pulls[0]['number']}/files?per_page=100")] if pulls else None

    with ThreadPoolExecutor(6) as pool:
        paths = dict(pool.map(changed, {run["head"] for run in runs if run["event"] == "pull_request"}))
    for run in runs:
        run["paths"] = paths.get(run["head"])
    Path(options.file).write_text(json.dumps(runs, indent=1) + "\n")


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


def listed(path, name):
    found = False
    for spec in (LISTS / f"{name}.txt").read_text().splitlines():
        if spec.startswith("#"):
            continue
        magic, _, pattern = spec.rpartition(")") if spec.startswith(":(") else ("", "", spec)
        if "glob" in magic:
            folder, any_depth = pattern.removesuffix("/**"), pattern.endswith("/**")
            depth = folder.count("/") + 1
            start = "/".join(path.split("/")[:depth])
            covers = fnmatch.fnmatch(start, folder) and (any_depth or start == path)
        else:
            covers = path == pattern or path.startswith(pattern + "/")
        if covers and "exclude" in magic:
            return False
        found = found or covers
    return found


def kind(run):
    if not run.get("paths"):
        return None
    return next((text for name, text in (("image", "can change the image"), ("rust", "Rust jobs only"))
                 if any(listed(path, name) for path in run["paths"])), "neither")


def kinds(options):
    groups = {}
    for run in successes(options):
        if kind(run):
            groups.setdefault(kind(run), []).append(run)
    for name, runs in sorted(groups.items()):
        show(name, runs)


def table(options):
    runs = successes(options)
    names = sorted({job["name"] for run in runs for job in run["jobs"]})
    print("run", "event", "change", "elapsed s", "runner s", *names, sep="\t")
    for run in runs:
        took = {job["name"]: seconds(job["started"], job["completed"]) for job in run["jobs"]}
        what = kind(run) or run["message"]
        print(run["id"], run["event"], what if run["event"] == "pull_request" or "lab" in what else "",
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
