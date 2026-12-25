"""The measuring tools against made-up runs and repositories. Nothing here reaches GitHub."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
FOLDER = "tests/experiment-3468"
LAB = "experiment/ci-time-3468-lab"
# Answers from a file, and cuts lists into pages as GitHub does. {"error": text} is what `gh` says when it fails.
GH = """#!/usr/bin/env python3
import json, os, sys, urllib.parse
url = urllib.parse.urlsplit(sys.argv[-1].split("two-bot-next/", 1)[1])
answer, query = json.load(open(os.environ["GH_ANSWERS"]))[url.path], dict(urllib.parse.parse_qsl(url.query))
if isinstance(answer, dict) and "error" in answer:
    sys.exit(f"gh: {answer['error']}")
if isinstance(answer, list):
    size = min(int(query.get("per_page", 30)), 100)
    answer = answer[(int(query.get("page", 1)) - 1) * size:][:size]
print(answer if isinstance(answer, str) else json.dumps(answer))
"""
# The made-up workflow is JSON, so the tests need no YAML package.
YAML = """import json
class YAML:
    def load(self, path): return json.loads(path.read_text())
    def dump(self, data, file): json.dump(data, file)
"""
NOT_FOUND = {"error": "Not Found (HTTP 404)"}
WORKFLOW = {"jobs": {"lint": {"steps": [
    {"name": "Remove files this job does not read", "if": "a pull request", "run": "inputs.sh keep-only rust"}]}}}


class Tools(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)
        self.write("bin/gh", GH).chmod(0o755)
        self.write("stub/ruamel/yaml.py", YAML)
        self.environment = os.environ | {
            "PATH": f"{self.folder / 'bin'}:{os.environ['PATH']}", "GH_ANSWERS": str(self.folder / "answers.json"),
            "PYTHONPATH": str(self.folder / "stub"), "PYTHONDONTWRITEBYTECODE": "1", "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_AUTHOR_NAME": "test", "GIT_AUTHOR_EMAIL": "test@example.invalid",
            "GIT_COMMITTER_NAME": "test", "GIT_COMMITTER_EMAIL": "test@example.invalid"}

    def write(self, path, text):
        path = self.folder / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def answer(self, **answers):
        self.write("answers.json", json.dumps(answers))

    def run_in(self, folder, *command):
        return subprocess.run([str(part) for part in command], cwd=self.folder / folder, env=self.environment,
                              capture_output=True, text=True)

    def git(self, folder, *command):
        done = self.run_in(folder, "git", *command)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout.strip()

    def commit(self, message):
        self.git("work", "add", "-A")
        self.git("work", "commit", "-qm", message)
        return self.git("work", "rev-parse", "HEAD")

    def repository(self):
        """A bare `origin`, and `work` with one commit that is older than the tools."""
        self.git(".", "init", "-q", "--bare", "-b", "main", "origin")
        self.git(".", "init", "-q", "-b", "main", "work")
        self.git("work", "remote", "add", "origin", self.folder / "origin")
        self.write("work/.github/workflows/ci.yml", json.dumps(WORKFLOW))
        for job in ("rust", "image"):
            self.write(f"work/.github/ci-inputs/not-{job}.txt", "docs\n")
        self.write("work/crates/bot/src/main.rs", "fn main() {}\n")
        self.write("work/docs/old-name.md", "a page that a pull request renames\n")
        return self.commit("before the tools")

    def add_tools(self):
        shutil.copytree(HERE, self.folder / "work" / FOLDER, dirs_exist_ok=True,
                        ignore=shutil.ignore_patterns("__pycache__", "results"))
        return self.commit("add the tools")


class LabTests(Tools):
    def test_a_push_from_inside_the_clone_uses_the_tools_it_started_with(self):
        without = self.repository()
        self.write(f"work/{FOLDER}/lab.py", "raise SystemExit('older tools ran')\n")
        older = self.commit("older tools")
        self.add_tools()
        for baseline in (without, older):
            with self.subTest(baseline=baseline):
                self.git("work", "checkout", "-q", "main")
                done = self.run_in("work", f"{FOLDER}/lab-push.sh", baseline, "bot")
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertEqual(self.git("origin", "rev-parse", f"{LAB}~2"), baseline)
                self.assertIn("lab-3468.yml", self.git("origin", "ls-tree", "-r", "--name-only", LAB))
                self.assertIn("Made-up change", self.git("origin", "show", f"{LAB}:crates/bot/src/main.rs"))

    def test_whole_refuses_audit_and_changes_nothing(self):
        self.repository()
        done = self.run_in("work", sys.executable, HERE / "lab.py", "whole", "--audit")
        self.assertEqual(done.returncode, 2, done.stderr)
        self.assertIn("--audit works only with jobs", done.stderr)
        self.assertEqual(self.git("work", "status", "--porcelain"), "")
        done = self.run_in("work", sys.executable, HERE / "lab.py", "jobs", "--jobs", "lint", "--audit")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("READ BUT REMOVED", (self.folder / "work/.github/workflows/lab-3468.yml").read_text())


class PathTests(Tools):
    """A pull request whose first commit was replaced by a push, so GitHub names no pull request for it."""

    def setUp(self):
        super().setUp()
        self.repository()
        self.add_tools()
        many = [f"docs/{number:03}.md" for number in range(350)]
        self.git("work", "checkout", "-qb", "change")
        for path in (*many, "docs/same.md", "src/last.rs"):
            self.write(f"work/{path}", "new\n")
        self.git("work", "mv", "docs/old-name.md", "docs/new-name.md")
        self.replaced = self.commit("change many files")
        # `main` gets one of those changes too, so the merge no longer changes that file.
        self.git("work", "checkout", "-q", "main")
        self.write("work/docs/same.md", "new\n")
        base = self.commit("the same change to one file")
        self.git("work", "checkout", "-q", "--detach")
        self.git("work", "merge", "-q", "--no-ff", "-m", "the merge GitHub tests", self.replaced)
        self.merge = self.git("work", "rev-parse", "HEAD")
        self.git("work", "checkout", "-q", "-B", "change", base)
        self.write("work/docs/late.md", "new\n")
        self.newest = self.commit("the commit that replaced it")
        self.git("work", "checkout", "-q", "main")
        self.write("work/crates/bot/src/main.rs", "fn main() { /* main moved on */ }\n")
        self.main = self.commit("another change")
        self.tested = sorted([*many, "docs/new-name.md", "docs/old-name.md", "src/last.rs"])
        self.estimated = sorted([*self.tested, "docs/same.md"])
        # Like GitHub, origin still has the replaced commits, but no branch leads to them.
        self.git("work", "push", "-q", "origin", "main", f"{self.newest}:refs/pull/7/head", f"{self.merge}:refs/pull/7/merge")
        self.git("work", "push", "-q", "origin", ":refs/pull/7/merge")
        self.git(".", "clone", "-q", "origin", "clone")

    def github(self, *runs, **changes):
        """Answers for runs of (head, log of the job that chose the jobs)."""
        pull = [{"number": 7, "base": {"sha": self.main}}]
        answers = {"commits/main": {"sha": self.main}, "pulls/7/files": [{"filename": "docs/late.md"}],
                   f"commits/{self.newest}/pulls": pull, f"commits/{self.deleted}/pulls": self.no_commit(self.deleted)}
        for number, (head, log) in enumerate(runs, 1):
            answers.setdefault(f"commits/{head}/pulls", [])
            # GitHub's comparison stops at 300 files, before the only one a Rust job reads.
            answers[f"compare/main...{head}"] = {"files": [{"filename": path} for path in self.estimated[:300]]}
            answers[f"actions/runs/{number}/jobs"] = {"jobs": [{"id": number, "name": "Changes"}]}
            answers[f"actions/jobs/{number}/logs"] = log
        self.answer(**answers | changes)

    # GitHub has neither commit any more. It still knows of the second one, but git cannot fetch it.
    deleted, unreachable = "1234567890" * 4, "abcdef0123" * 4

    @staticmethod
    def no_commit(head):
        return {"error": f"No commit found for SHA: {head} (HTTP 422)"}

    def checkout_log(self, merge):
        return ("2026-12-22T13:57:14.6274870Z [command]/usr/bin/git -c protocol.version=2 fetch --no-tags --prune "
                f"--filter=blob:none --depth=2 origin +{merge}:refs/remotes/pull/7/merge")

    def test_every_run_gets_the_paths_it_tested_or_says_that_it_did_not(self):
        exact, from_main = "the merge the run tested", "estimate from main"
        from_pull, unknown = "estimate from its pull request's current base", "unknown, no longer on GitHub"
        cases = [(self.replaced, self.checkout_log(self.merge), self.tested, exact),
                 (self.replaced, NOT_FOUND, self.estimated, from_main),
                 (self.replaced, self.checkout_log(self.deleted), self.estimated, from_main),
                 (self.newest, NOT_FOUND, ["docs/late.md"], from_pull),
                 (self.deleted, NOT_FOUND, None, unknown),
                 (self.unreachable, NOT_FOUND, None, unknown)]
        self.github(*(case[:2] for case in cases))
        at = "2026-12-22T14:0{}:00Z".format
        job = {"name": "Test", "created": at(0), "started": at(1), "completed": at(2), "steps": {}}
        run = {"attempt": 1, "conclusion": "success", "created": at(0), "message": "made up", "jobs": [job]}
        runs = self.write("runs.json", json.dumps(
            [run | {"id": number, "event": "pull_request", "head": case[0]} for number, case in enumerate(cases, 1)]
            + [run | {"id": 9, "event": "push", "head": self.main, "message": "add a label"}]))
        done = self.run_in("clone", sys.executable, f"{FOLDER}/history.py", "paths", runs)
        self.assertEqual(done.returncode, 0, done.stderr)
        *found, push = json.loads(runs.read_text())
        self.assertEqual([(run["paths"], run["paths_from"]) for run in found], [case[2:] for case in cases])
        self.assertNotIn("paths", push)
        self.assertEqual(sorted(done.stdout.splitlines()), [
            f"1 of 6 pull request runs, {from_pull}: 4", f"1 of 6 pull request runs, {exact}",
            f"2 of 6 pull request runs, {from_main}: 2 3", f"2 of 6 pull request runs, {unknown}: 5 6"])
        done = self.run_in("clone", sys.executable, f"{FOLDER}/history.py", "kinds", runs)
        self.assertEqual([line for line in done.stdout.splitlines() if not line.startswith("  ")],
                         ["can change the image (2 of 3 from estimated paths)", "neither (1 of 1 from estimated paths)",
                          unknown], done.stderr)
        done = self.run_in("clone", sys.executable, f"{FOLDER}/history.py", "table", runs)
        self.assertEqual([line.split("\t")[2] for line in done.stdout.splitlines()[1:]],
                         ["can change the image"] * 3 + ["neither", unknown, unknown, ""], done.stderr)

    def known_failures(self, *failures):
        self.write(f"clone/{FOLDER}/known-failures.json", json.dumps(
            [{"commit": head, "job": job, "was": [{"run": number}]} for number, (head, job) in enumerate(failures, 1)]))

    def test_routes_use_the_same_paths_and_only_lint_needs_none(self):
        exact = (self.replaced, self.checkout_log(self.merge))
        self.known_failures((self.replaced, "test"), (self.replaced, "test"), (self.deleted, "lint"))
        self.github(exact, (self.replaced, NOT_FOUND), (self.deleted, NOT_FOUND))
        expected = [f"runs test for {self.replaced[:9]}, {len(self.tested)} changed files, the merge the run tested",
                    f"runs test for {self.replaced[:9]}, {len(self.estimated)} changed files, estimate from main",
                    f"runs lint for {self.deleted[:9]}, ? changed files, unknown, no longer on GitHub"]
        done = self.run_in("clone", sys.executable, f"{FOLDER}/replay.py", "routes")
        self.assertEqual((done.returncode, done.stdout.splitlines()), (0, expected), done.stderr)
        self.known_failures((self.replaced, "test"), (self.deleted, "test"), (self.deleted, "rust"))
        self.github(exact, (self.deleted, NOT_FOUND), (self.deleted, NOT_FOUND))
        done = self.run_in("clone", sys.executable, f"{FOLDER}/replay.py", "routes")
        self.assertEqual((done.returncode, done.stdout.splitlines()), (1, [expected[0]] + [
            f"UNKNOWN {job} for {self.deleted[:9]}, ? changed files, unknown, no longer on GitHub"
            for job in ("test", "rust")]), done.stderr)

    def test_any_other_error_stops_the_tools_and_records_nothing(self):
        pulls, log = f"commits/{self.replaced}/pulls", "actions/jobs/2/logs"
        runs = [{"id": number, "event": "pull_request", "head": self.replaced} for number in (1, 2)]
        self.known_failures((self.replaced, "test"), (self.replaced, "test"))
        for path, error in ((log, "API rate limit exceeded (HTTP 403)"), (log, "Bad credentials (HTTP 401)"),
                            (pulls, "API rate limit exceeded (HTTP 403)"), (pulls, "Bad credentials (HTTP 401)"),
                            (pulls, "Not Found (HTTP 404)"), (pulls, "Validation Failed (HTTP 422)"),
                            (pulls, self.no_commit(self.deleted)["error"]), (pulls, "Server Error (HTTP 502)")):
            self.github((self.replaced, self.checkout_log(self.merge)), (self.replaced, NOT_FOUND), **{path: {"error": error}})
            for tool in ("history.py", "replay.py"):
                with self.subTest(tool=tool, path=path.split("/")[-1], error=error):
                    file = self.write("runs.json", json.dumps(runs))
                    command = ["paths", file] if tool == "history.py" else ["routes"]
                    done = self.run_in("clone", sys.executable, f"{FOLDER}/{tool}", *command)
                    self.assertEqual((done.returncode, done.stdout), (1, ""))
                    self.assertIn(error, done.stderr)
                    self.assertEqual(json.loads(file.read_text()), runs)


class EvidenceTests(Tools):
    def test_a_passing_script_is_not_evidence_that_it_failed(self):
        failure = next(f for f in json.loads((HERE / "known-failures.json").read_text())
                       if f["commit"].startswith("90120a2aa"))
        for word, verdict in (("ok  ", "MISSED"), ("FAIL", "caught")):
            with self.subTest(verdict=verdict):
                self.answer(**{
                    "actions/runs/1/jobs": {"jobs": [{
                        "id": 1, "name": f"lint {failure['commit']}", "conclusion": "failure",
                        "steps": [{"name": "cargo-deny", "conclusion": "failure"}]}]},
                    "actions/jobs/1/logs": f"2026-12-23T01:00:00Z {word}  scripts/ci/test_staging_absence_check.py  5.3s"})
                done = self.run_in(".", sys.executable, HERE / "replay.py", "check", "1")
                self.assertIn(f"{verdict} lint 90120a2aa, failed: cargo-deny", done.stdout, done.stderr)


if __name__ == "__main__":
    unittest.main()
