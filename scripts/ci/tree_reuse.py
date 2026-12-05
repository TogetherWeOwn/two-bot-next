#!/usr/bin/env python3
"""Decide whether a push to main may attest `ci-ok` from a tree-identical PR run.

Needs a squash of `before` whose tree equals its merged PR head (which contains
`before`), and that head's newest check.yml run, bound to the PR at base
`before`, listing every required job and shard once, all passed in its latest
attempt, with ci-ok's full-suite marker. Anything else, including any lookup
error, is `reuse=false` (full suite). Always exits 0.
"""

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json, no_redirect_opener, read_with_overflow
sys.path.pop(0)

LIMIT = 8 * 1024 * 1024
SHA = re.compile(r"[0-9a-f]{40}")
MARKER_STEP = "Attest full required suite for tree reuse"
# Lanes a PR may skip: `rust tests` runs only on schedule/dispatch, and `rust
# nextest` only when job-inputs selects `nextest` (ci-ok fails it if selected
# and not green). Main pushes run neither, so their skip never hides a lane.
PR_SKIP_ALLOWED = {"rust tests", "rust nextest", "coverage archive build", "coverage shard"}
EXEMPT = {"ci-evidence", "container smoke"}  # outside ci-ok; smoke reruns on main
# ci-ok lanes of a full PR run (pinned to check.yml by test_tree_reuse.py).
REQUIRED = {"ci-ok", "job inputs changed", "container inputs changed", "check", "audio receive privacy", "coverage plan",
            "patch coverage", "ignored db (stores)", "ignored db (runtime)", "worker check",
            "parity docs", "community db", "feeds db check", "moderation db", "fuzz compile",
            "prior revision database compatibility", "PR SBOM dry-run / image scan and SBOM",
            "PR SBOM dry-run / verify SBOM inventories and evidence"}
# A full PR plan runs two sweep partitions, one extras shard and one
# dedicated-leg shard. Main's full matrix runs when reuse is unavailable.
SHARD_PREFIX, PR_SHARDS = "coverage shard (", 4
KEYS = ("reuse", "reason", "source-sha", "source-pr", "source-run-id",
        "source-run-attempt", "main-tree", "source-tree")


class NoReuse(Exception):
    """A reuse condition failed."""


def require(condition, reason):
    if not condition:
        raise NoReuse(reason)


def github_api(token):
    opener = no_redirect_opener()

    def get(path):
        request = urllib.request.Request(f"https://api.github.com/{path}", headers={
            "Accept": "application/vnd.github+json", "Authorization": f"Bearer {token}",
            "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "two-bot-next-tree-reuse"})
        with opener.open(request, timeout=10) as response:
            raw = read_with_overflow(response, LIMIT)
        require(len(raw) <= LIMIT, f"{path}: response over {LIMIT} bytes")
        return decode_json(raw, max_depth=16)
    return get


def run_git(*args, cwd=None):
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True,
                          text=True, timeout=45).stdout.strip()


def listing(page, key):
    rows = page.get(key) if isinstance(page, dict) else None
    require(isinstance(rows, list) and rows, f"no {key} in the response")
    require(page.get("total_count") == len(rows), f"{key} list is paginated; not reusing")
    require(all(isinstance(row, dict) for row in rows), f"malformed {key}")
    return rows


def check_source(api, repo, number, head, before):
    runs = [run for run in listing(api(
        f"repos/{repo}/actions/workflows/check.yml/runs?head_sha={head}&event=pull_request&per_page=100"),
        "workflow_runs") if run.get("head_sha") == head and run.get("event") == "pull_request"]
    require(runs, f"no check.yml pull_request run on {head}")
    run = max(runs, key=lambda row: (str(row.get("created_at")), row.get("id") or 0))
    attempt = run.get("run_attempt")
    require(type(run.get("id")) is int and type(attempt) is int, "source run has no id or attempt")
    require(str(run.get("path", "")).split("@", 1)[0] == ".github/workflows/check.yml", "source run is not check.yml")
    require((run.get("head_repository") or {}).get("full_name") == repo, "source run head is not this repo")
    require(run.get("status") == "completed" and run.get("conclusion") in {"success", "failure"},
            f"newest source run {run['id']} is {run.get('status')}/{run.get('conclusion')}")
    jobs = listing(api(f"repos/{repo}/actions/runs/{run['id']}/attempts/{attempt}/jobs?per_page=100"), "jobs")
    names = [str(job.get("name")) for job in jobs]
    require(len(names) == len(set(names)), "source run lists a job twice")
    missing = REQUIRED - set(names)
    require(not missing, f"source run lacks {sorted(missing)} (incomplete or partial attempt)")
    shards = sorted(int(m[1]) for name in names if (m := re.match(r"coverage shard \((\d+),", name)))
    require(shards == list(range(PR_SHARDS)) == list(range(sum(n.startswith(SHARD_PREFIX) for n in names))),
            f"source run does not list coverage shards 0..{PR_SHARDS - 1} once each")
    marker = False
    for job in jobs:
        name = str(job.get("name"))
        require(job.get("run_attempt") == attempt, f"`{name}` is carried over from an earlier attempt (partial re-run)")
        conclusion = job.get("conclusion")
        if name in EXEMPT or (name in PR_SKIP_ALLOWED and conclusion == "skipped"):
            continue
        require(job.get("status") == "completed" and conclusion == "success",
                f"`{name}` concluded {conclusion!r} in the source run")
        # The marker names the PR and the merge ref's first parent it tested
        # (GitHub drops a run's PR association once the branch is deleted).
        marker = marker or (name == "ci-ok" and any(
            isinstance(step, dict) and step.get("conclusion") == "success"
            and step.get("name") == f"{MARKER_STEP} (PR {number} base {before})" for step in job.get("steps") or []))
    require(marker, f"source run has no full-suite marker for PR #{number} at base before")
    latest = api(f"repos/{repo}/actions/runs/{run['id']}")
    require(all(latest.get(key) == run.get(key) for key in ("run_attempt", "status", "conclusion")),
            "source run changed during the lookup")
    return run


def decide(repo, main_sha, before, api, git):
    result = dict.fromkeys(KEYS, "") | {"reuse": "false"}
    try:
        require(SHA.fullmatch(main_sha or "") and SHA.fullmatch(before or ""), "main or before SHA is not a full hash")
        parents = git("rev-list", "--parents", "-n", "1", main_sha).split()[1:]
        require(len(parents) == 1, f"main commit has {len(parents)} parents; only squash merges reuse")
        require(parents == [before], "main commit's parent is not the push's before SHA")
        result["main-tree"] = git("rev-parse", f"{main_sha}^{{tree}}")
        pulls = api(f"repos/{repo}/commits/{main_sha}/pulls?per_page=100")
        merged = ([pull for pull in pulls if isinstance(pull, dict) and pull.get("merged_at")
                  and pull.get("merge_commit_sha") == main_sha
                  and (pull.get("base") or {}).get("ref") == "main"
                  and ((pull.get("base") or {}).get("repo") or {}).get("full_name") == repo]
                  if isinstance(pulls, list) else [])
        require(len(merged) == 1, f"expected one PR merged as {main_sha}, found {len(merged)}")
        head = str((merged[0].get("head") or {}).get("sha"))
        require(((merged[0].get("head") or {}).get("repo") or {}).get("full_name") == repo,
                "merged PR head is not in this repo (fork PRs never reuse)")
        require(SHA.fullmatch(head) and type(merged[0].get("number")) is int, "merged PR has no head or number")
        result.update({"source-pr": str(merged[0]["number"]), "source-sha": head})
        try:
            git("cat-file", "-e", f"{head}^{{commit}}")
        except subprocess.CalledProcessError:
            git("fetch", "--no-tags", "--quiet", "origin", head)
        result["source-tree"] = git("rev-parse", f"{head}^{{tree}}")
        require(SHA.fullmatch(result["main-tree"]) and result["source-tree"] == result["main-tree"],
                f"tree differs: main {result['main-tree']} vs PR head {result['source-tree']}")
        try:
            git("merge-base", "--is-ancestor", parents[0], head)
        except subprocess.CalledProcessError:
            raise NoReuse("PR head lacks main's previous tip, so its run tested another merge tree")
        run = check_source(api, repo, merged[0]["number"], head, before)
        result.update({"source-run-id": str(run["id"]), "source-run-attempt": str(run["run_attempt"])})
    except NoReuse as exc:
        return result | {"reason": str(exc)}
    except Exception as exc:  # fail closed: any lookup error runs the full suite
        return result | {"reason": f"lookup error fails closed: {type(exc).__name__}: {exc}"}
    return result | {"reuse": "true", "reason": (
        f"tree equals PR #{result['source-pr']} head, whose full suite passed in "
        f"check.yml run {result['source-run-id']} attempt {result['source-run-attempt']}")}


def write_outputs(result, output_path, summary_path):
    lines = [f"{key}={' '.join(str(result[key]).split())[:400]}" for key in KEYS]
    print("\n".join(f"tree-reuse {line}" for line in lines))
    for path, text in ((output_path, "".join(line + "\n" for line in lines)),
                       (summary_path, "### Tree-identical reuse lookup\n\n"
                        + "".join(f"- `{line}`\n" for line in lines))):
        if path:
            with open(path, "a", encoding="utf-8") as out:
                out.write(text)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--repo", required=True)
    parser.add_argument("--main-sha", required=True)
    parser.add_argument("--before", required=True)
    args = parser.parse_args(argv)
    token = os.environ.get("GH_TOKEN", "")
    result = (decide(args.repo, args.main_sha, args.before, github_api(token), run_git) if token else
              dict.fromkeys(KEYS, "") | {"reuse": "false", "reason": "no GH_TOKEN for the lookup"})
    write_outputs(result, os.environ.get("GITHUB_OUTPUT"), os.environ.get("GITHUB_STEP_SUMMARY"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
