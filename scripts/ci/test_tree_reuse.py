"""Replay tree_reuse.py on real git histories with fixture API answers (hermetic)."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import urllib.error

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parent))
import tree_reuse

REPO = "owner/repo"
SHA_RE = tree_reuse.SHA
ROOT = Path(__file__).resolve().parents[2]
NAMES = (sorted(tree_reuse.REQUIRED - {"ci-ok"}) + ["container smoke"]
         + [f"coverage shard ({index}, legs)" for index in range(tree_reuse.SHARDS)])


def jobs(attempt=1, marker="success", pr=7, base="{before}", **conclusions):
    rows = [{"name": name, "status": "completed", "conclusion": conclusions.get(name, "success"),
             "run_attempt": attempt} for name in NAMES]
    rows += [{"name": name, "status": "completed", "conclusion": "skipped", "run_attempt": attempt}
             for name in tree_reuse.PR_SKIP_ALLOWED]
    return rows + [{"name": "ci-ok", "status": "completed", "conclusion": "success", "run_attempt": attempt,
                    "steps": [{"name": f"{tree_reuse.MARKER_STEP} (PR {pr} base {base})", "conclusion": marker}]}]


class TreeReuseReplayTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        for args in (("init", "-q", "-b", "main"), ("config", "user.email", "ci@example.invalid"),
                     ("config", "user.name", "CI fixture")):
            self.git(*args)
        self.base = self.commit("base", {"README.md": "base\n", ".github/workflows/check.yml": "x\n"})

    def git(self, *args):
        return tree_reuse.run_git(*args, cwd=self.root)

    def commit(self, message, files):
        for path, text in files.items():
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            (self.root / path).write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)
        return self.git("rev-parse", "HEAD")

    def pr_head(self, files):
        self.git("switch", "-q", "-c", f"topic{len(files)}{list(files)[0].replace('/', '-')}")
        head = self.commit("feature", files)
        self.git("switch", "-q", "main")
        return head

    def squash(self, head):
        self.git("merge", "-q", "--squash", head)
        return self.commit("squash", {})

    def decide(self, head, main_sha, job_rows=None, run=None, pulls=None, fail=None, git=None, before=None,
               latest=None):
        run = {"id": 4242, "run_attempt": 1, "status": "completed", "conclusion": "success",
               "event": "pull_request", "head_sha": head, "path": ".github/workflows/check.yml@refs/pull/7/merge",
               "created_at": "2026-12-01T10:00:00Z",
               "head_repository": {"full_name": REPO}, **(run or {})}
        job_rows = jobs() if job_rows is None else job_rows
        if pulls is None:
            pulls = [{"number": 7, "merge_commit_sha": main_sha, "merged_at": "t",
                      "base": {"ref": "main", "repo": {"full_name": REPO}},
                      "head": {"sha": head, "repo": {"full_name": REPO}}}]
        if before is None and SHA_RE.fullmatch(main_sha):
            before = self.git("rev-list", "--parents", "-n", "1", main_sha).split()[1:2]
            before = before[0] if before else ""
        for job in job_rows:
            for step in job.get("steps", []):
                step["name"] = step["name"].replace("{before}", before or "")
        self.calls = []

        def api(path):
            self.calls.append(path)
            if fail and fail in path:
                raise urllib.error.URLError("fixture outage")
            if "/pulls" in path:
                return pulls
            if "/jobs" in path:
                return {"total_count": len(job_rows), "jobs": job_rows}
            if path.endswith(f"/runs/{run['id']}"):
                return run | (latest or {})
            return {"total_count": 1, "workflow_runs": [run]}
        return tree_reuse.decide(REPO, main_sha, before or "", api,
                                 git or (lambda *a: tree_reuse.run_git(*a, cwd=self.root)))

    def merged(self):
        head = self.pr_head({"src/feature.rs": "feature\n"})
        return head, self.squash(head)

    def assertNoReuse(self, result, reason):
        self.assertEqual(result["reuse"], "false")
        self.assertIn(reason, result["reason"])

    def test_identical_tree_attests_from_the_full_source_run(self):
        head, main_sha = self.merged()
        result = self.decide(head, main_sha)
        self.assertEqual(result["reuse"], "true", result["reason"])
        tree = self.git("rev-parse", f"{main_sha}^{{tree}}")
        self.assertEqual((result["main-tree"], result["source-tree"], result["source-sha"]), (tree, tree, head))
        self.assertEqual((result["source-pr"], result["source-run-id"], result["source-run-attempt"]),
                         ("7", "4242", "1"))
        # A full re-run (every job re-ran in attempt 2) is a complete suite, and a deleted
        # branch (GitHub then drops the run's PR association) does not matter.
        self.assertEqual(self.decide(head, main_sha, jobs(attempt=2), {"run_attempt": 2})["reuse"], "true")
        self.assertEqual(self.decide(head, main_sha, run={"pull_requests": []})["reuse"], "true")

    def test_changed_tree_or_moved_base_runs_the_full_suite(self):
        head = self.pr_head({"src/feature.rs": "feature\n"})
        self.commit("another PR lands first", {"other.md": "x\n"})
        self.assertNoReuse(self.decide(head, self.squash(head)), "tree differs")
        self.assertFalse(any("actions/" in call for call in self.calls))
        # Equal tree, but the head lacks main's previous tip: its run tested another merge ref.
        head = self.pr_head({"shared.md": "same\n"})
        self.commit("same content lands on main", {"shared.md": "same\n"})
        empty = self.git("commit-tree", self.git("rev-parse", "HEAD^{tree}"), "-p", "HEAD", "-m", "squash")
        self.assertNoReuse(self.decide(head, empty), "previous tip")

    def test_lookup_errors_fail_closed_to_the_full_suite(self):
        head, main_sha = self.merged()
        for fail in ("/pulls", "/runs?", "/jobs"):
            with self.subTest(fail=fail):
                self.assertNoReuse(self.decide(head, main_sha, fail=fail), "lookup error fails closed")

        def git_hangs(*args):
            raise subprocess.TimeoutExpired(["git", *args], 120)
        self.assertNoReuse(self.decide(head, main_sha, git=git_hangs, before="a" * 40), "TimeoutExpired")
        self.assertNoReuse(self.decide(head, "not-a-sha"), "full hash")
        self.assertNoReuse(self.decide(head, main_sha, before="a" * 40), "before SHA")

    def test_affected_only_partial_or_failed_source_does_not_qualify(self):
        head, main_sha = self.merged()
        partial = jobs(attempt=2)
        partial[0]["run_attempt"] = 1
        last = tree_reuse.SHARDS - 1
        twin = [job for job in jobs() if not job["name"].startswith(f"coverage shard ({last}")]
        twin.append(twin[0] | {"name": f"coverage shard ({last - 1}, other legs)"})
        cases = {
            "incomplete or partial attempt": ([job for job in jobs() if "SBOM" not in job["name"]], None),
            "lists a job twice": (jobs() + [jobs()[-1]], None),
            "is completed/cancelled": (None, {"conclusion": "cancelled"}),
            "no full-suite marker for PR #7 (other PR)": (jobs(pr=8), None),
            "no full-suite marker for PR #7 (tested on an older base)": (jobs(base="e" * 40), None),
            "source run head is not this repo": (None, {"head_repository": {"full_name": "fork/repo"}}),
            f"shards 0..{tree_reuse.SHARDS - 1} once each": (twin, None),
            "not check.yml": (None, {"path": ".github/workflows/other.yml"}),
            "no full-suite marker (draft or affected-only)": (jobs(marker="skipped"), None),
            "`fuzz compile` concluded 'skipped'": (jobs(**{"fuzz compile": "skipped"}), None),
            "`patch coverage` concluded 'failure'": (jobs(**{"patch coverage": "failure"}), None),
            "`check` concluded 'cancelled'": (jobs(check="cancelled"), None),
            "partial re-run": (partial, {"run_attempt": 2}),
            "lacks ['worker check']": ([job for job in jobs() if job["name"] != "worker check"], None),
            "is in_progress": (None, {"status": "in_progress"}),
        }
        for reason, (job_rows, run) in cases.items():
            with self.subTest(reason=reason):
                self.assertNoReuse(self.decide(head, main_sha, job_rows, run), reason.split(" (")[0])
        # Exempt jobs never decide: advisory smoke may fail, evidence may still run.
        self.assertNoReuse(self.decide(head, main_sha, latest={"run_attempt": 2}), "changed during the lookup")
        rows = jobs(**{"container smoke": "failure"}) + [{"name": "ci-evidence", "run_attempt": 1}]
        self.assertEqual(self.decide(head, main_sha, rows)["reuse"], "true")

    def test_commit_shape_and_pr_association_are_strict(self):
        head, main_sha = self.merged()
        pull = {"number": 7, "merge_commit_sha": main_sha, "merged_at": "t",
                "base": {"ref": "main", "repo": {"full_name": REPO}}, "head": {"sha": head, "repo": {"full_name": REPO}}}
        for label, pulls in {"none": [], "other commit": [pull | {"merge_commit_sha": "f" * 40}],
                             "unmerged": [pull | {"merged_at": None}], "two": [pull, pull],
                             "other base": [pull | {"base": {"ref": "release", "repo": {"full_name": REPO}}}],
                             "other repo": [pull | {"base": {"ref": "main", "repo": {"full_name": "x/y"}}}]}.items():
            with self.subTest(case=label):
                self.assertNoReuse(self.decide(head, main_sha, pulls=pulls), "merged as")
        fork = pull | {"head": {"sha": head, "repo": {"full_name": "fork/repo"}}}
        self.assertNoReuse(self.decide(head, main_sha, pulls=[fork]), "fork PRs never reuse")
        merge = self.git("commit-tree", self.git("rev-parse", f"{main_sha}^{{tree}}"),
                         "-p", self.base, "-p", head, "-m", "merge")
        self.assertNoReuse(self.decide(head, merge, before=self.base), "2 parents")

    def test_required_names_match_check_yml(self):
        # A renamed or added lane must be pinned here, or reuse would stop
        # checking it (or, for a stale name, never grant reuse at all).
        load = lambda name: yaml.safe_load((ROOT / ".github/workflows" / name).read_text())["jobs"]
        jobs, sbom = load("check.yml"), load("sbom.yml")
        names = {jobs[job].get("name", job) for job in jobs["ci-ok"]["needs"]} | {"ci-ok"}
        names -= tree_reuse.PR_SKIP_ALLOWED | {"coverage shard", "PR SBOM dry-run"}
        names |= {f"PR SBOM dry-run / {job.get('name')}" for job in sbom.values()}
        self.assertEqual(names, tree_reuse.REQUIRED)
        plan = jobs["coverage-plan"]["steps"][-1]
        self.assertIn('--shards 2 --sweep-partitions "$SWEEP_PARTITIONS"', plan["run"])
        self.assertEqual(plan["env"]["SWEEP_PARTITIONS"], "8")
        self.assertEqual(tree_reuse.SHARDS, 8 + 1 + 2)

    def test_cli_writes_one_line_outputs_and_never_fails(self):
        out, summary = self.root / "out", self.root / "summary"
        tree_reuse.write_outputs(dict.fromkeys(tree_reuse.KEYS, "x") | {"reason": "a\nb"}, out, summary)
        values = dict(line.split("=", 1) for line in out.read_text().splitlines())
        self.assertEqual((tuple(values), values["reason"]), (tree_reuse.KEYS, "a b"))
        self.assertIn("reason=a b", summary.read_text())
        out.write_text("")
        env = {k: v for k, v in os.environ.items() if k != "GH_TOKEN"} | {"GITHUB_OUTPUT": str(out)}
        proc = subprocess.run([sys.executable, "-I", tree_reuse.__file__, "--repo", REPO, "--main-sha", "a" * 40, "--before", "b" * 40],
                              cwd=self.root, env=env, capture_output=True, text=True, timeout=30)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("reuse=false", out.read_text())


if __name__ == "__main__":
    unittest.main()
