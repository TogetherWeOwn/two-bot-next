#!/usr/bin/env python3
"""What the workflow files do for a merge, an old dispatch and an approved release. Everything runs offline."""

import ast
import itertools
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_candidate as rc  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = {path.name: yaml.safe_load(path.read_text()) for path in (ROOT / ".github/workflows").glob("*.yml")}
MANUAL = {"workflow_dispatch", "workflow_call"}
SHA, BASE = "a" * 40, "b" * 40
# Two builds of BASE.
OLD, NEW = "aaaaaaaa-2222-4333-8444-555555555555", "bbbbbbbb-2222-4333-8444-555555555555"
CANDIDATE = {"candidate_run": "900", "manifest_sha256": "b" * 64, "approval": "c2ln"}
# Jobs that use a production environment and change nothing there.
READS = {("production-metrics-readback.yml", "readback"), ("production-ownership-status.yml", "status"),
         ("release-prepare.yml", "migrations")}
# Manual data maintenance behind its own reviewed environment. It ships no code; see docs/release-candidates.md.
MAINTENANCE = {("production-statbot-backfill.yml", "backfill")}


def triggers(workflow):
    on = workflow.get(True, workflow.get("on"))
    return {on} if isinstance(on, str) else set(on)


def changes_production(workflow, job):
    environment = job.get("environment")
    name = environment.get("name") if isinstance(environment, dict) else environment
    permissions = job.get("permissions", workflow.get("permissions")) or {}
    return ("production" in str(name) or permissions == "write-all" or "contents" in permissions and permissions["contents"] == "write"
            or "DISCORD_RELEASE_WEBHOOK_URL" in str(job))


def evaluate(expression, facts):
    """GitHub's `if` for the operators these workflows use. A bare condition also needs success(), which a cancelled run never has."""
    text = re.sub(r"^\$\{\{(.*)\}\}$", r"\1", str(expression).strip(), flags=re.S)
    implicit = not re.search(r"\b(always|cancelled|failure|success)\(\)", text)
    text = re.sub(r"'[^']*'|\b[a-z_]+(?:\.[\w-]+)+", lambda m: m[0] if m[0][0] == "'" else f"look({m[0]!r})", text)
    text = text.replace("!=", "<>").replace("!", " not ").replace("<>", "!=").replace("&&", " and ").replace("||", " or ")
    names = {"look": lambda name: facts.get(name, ""), "always": lambda: True, "cancelled": lambda: facts["cancelled"],
             "success": lambda: facts["success"], "failure": lambda: facts["failure"], "startsWith": lambda text, start: text.startswith(start),
             "contains": lambda text, part: part in text}
    return (not implicit or facts["success"]) and bool(eval(" ".join(text.split()), {"__builtins__": {}}, names))  # noqa: S307


def simulate(name, inputs, results=None, outputs=None, cancelled=False):
    """The result of every job of a dispatch, given what the jobs that run would answer.

    success() and failure() look at every job above, not only at the direct ones: a job behind a skipped job is skipped too,
    even when the job between them ran. `needs` holds the direct ones only, with the outputs of a job that failed after it wrote them."""
    results, outputs, done = results or {}, outputs or {}, {}
    jobs, above = dict(WORKFLOWS[name]["jobs"]), {}
    while jobs:
        job_name = next(n for n, job in jobs.items() if set(needs(job)) <= set(done))
        job = jobs.pop(job_name)
        parents = needs(job)
        above[job_name] = set(parents).union(*(above[p] for p in parents))
        states = {done[a] for a in above[job_name]}
        facts = {"github.repository": rc.REPO, "github.ref": "refs/heads/main",
                 "success": states <= {"success"} and not cancelled, "failure": "failure" in states, "cancelled": cancelled,
                 **{f"inputs.{k}": v for k, v in inputs.items()}, **{f"needs.{p}.result": done[p] for p in parents},
                 **{f"needs.{p}.outputs.{k}": v for p in parents if done[p] != "skipped" for k, v in outputs.get(p, {}).items()}}
        done[job_name] = results.get(job_name, "success") if evaluate(job.get("if", "success()"), facts) else "skipped"
    return done


def needs(job):
    return [job["needs"]] if isinstance(job.get("needs"), str) else job.get("needs", [])


def step(workflow, job, name):
    return next(s for s in WORKFLOWS[workflow]["jobs"][job]["steps"] if s.get("name") == name)


class Shell:
    """Runs a workflow step's own shell in a scratch directory, with some commands replaced by Python."""

    def __init__(self, directory, **commands):
        self.root = Path(directory)
        for name, code in commands.items():
            (self.root / "bin").mkdir(exist_ok=True)
            (self.root / "bin" / name).write_text(f"#!{sys.executable}\n{code}\n")
            (self.root / "bin" / name).chmod(0o755)

    def run(self, s, **env):
        return subprocess.run(["bash", "-e", "-o", "pipefail", "-c", s["run"]], cwd=self.root, capture_output=True, text=True, timeout=60, env={
            "PATH": f"{self.root / 'bin'}:{os.environ['PATH']}", "GITHUB_OUTPUT": str(self.root / "output"), "RUNNER_TEMP": str(self.root),
            "CLOUDFLARE_ACCOUNT_ID": "c" * 32, "CLOUDFLARE_API_TOKEN": "t" * 40, "PYTHONDONTWRITEBYTECODE": "1"} | env)


class Merges(unittest.TestCase):
    def test_no_merge_tag_schedule_or_pull_request_reaches_production_or_publishes(self):
        for name, workflow in WORKFLOWS.items():
            if triggers(workflow) - MANUAL:
                for job_name, job in workflow["jobs"].items():
                    self.assertFalse(changes_production(workflow, job), f"{name}: {job_name} runs on {triggers(workflow) - MANUAL}")

    def test_the_production_workflows_and_their_gate_are_manual_only(self):
        for name in (*(workflow for workflow, _ in rc.COMPONENTS.values()), Path(rc.PREPARE).name):
            self.assertEqual(triggers(WORKFLOWS[name]), {"workflow_dispatch"}, name)
        self.assertEqual(triggers(WORKFLOWS["release-gate.yml"]), {"workflow_call"})

    def test_a_job_that_changes_production_is_gated_or_a_known_exception(self):
        gated = {workflow for workflow, _ in rc.COMPONENTS.values()}
        for name, workflow in WORKFLOWS.items():
            for job_name, job in workflow["jobs"].items():
                if changes_production(workflow, job) and (name, job_name) not in READS | MAINTENANCE:
                    self.assertIn(name, gated, job_name)
                    self.assertIn("gate", needs(job), f"{name}: {job_name}")

    def test_no_workflow_starts_a_production_workflow_except_music_staging(self):
        starts = [(name, line.strip()) for name, workflow in WORKFLOWS.items() for job in workflow["jobs"].values()
                  for s in job.get("steps", []) for line in str(s.get("run", "")).splitlines()
                  if "gh workflow run" in line or "/dispatches" in line]
        self.assertEqual(starts, [("deploy-music-auto.yml",
                                   'gh workflow run deploy-music-production.yml --ref main -f action=staging -f sha="$SHA"')])

    def test_the_automatic_music_upload_changes_staging_only(self):
        done = simulate("deploy-music-production.yml", {"action": "staging", "sha": SHA})
        self.assertEqual(done, {"guard": "success", "live": "skipped", "gate": "skipped", "staging": "success", "production": "skipped",
                                "drain": "skipped", "result": "skipped"})


class Preparation(unittest.TestCase):
    """The build jobs run the source's own code, so they may only see a commit that `resolve` accepted."""

    NAME = Path(rc.PREPARE).name

    def test_only_resolve_reads_the_dispatch_inputs(self):
        jobs = WORKFLOWS[self.NAME]["jobs"]
        for name, job in jobs.items():
            if name in ("music_live", "worker_live"):  # they only ask whether their Worker is wanted
                self.assertEqual(job["if"], "contains(inputs.scopes, 'music')" if name == "music_live" else
                                 "contains(inputs.scopes, 'worker') || contains(inputs.scopes, 'migrations')")
                job = {key: value for key, value in job.items() if key != "if"}
            if name != "resolve":
                self.assertNotRegex(str(job), r"\binputs\b|github\.event", name)
        self.assertEqual(jobs["resolve"]["outputs"]["source_sha"], "${{ steps.resolve.outputs.source_sha }}")
        self.assertEqual(jobs["resolve"]["steps"][0]["with"]["ref"], "${{ github.sha }}", "validation runs main's own code")

    def test_every_build_proves_its_commit_is_on_main_before_it_runs_any_of_it(self):
        builds = [(self.NAME, name, "${{ needs.resolve.outputs.source_sha }}") for name in ("worker", "migration_safety", "migrations", "music")]
        for workflow, name, sha in [*builds, ("release.yml", "quality", "${{ needs.gate.outputs.source_sha }}")]:
            job = WORKFLOWS[workflow]["jobs"][name]
            main, switch = job["steps"][:2]
            self.assertEqual((main["with"]["ref"], main["with"]["fetch-depth"]), ("${{ github.sha }}", 0), name)
            self.assertEqual((switch["uses"], switch["with"]), ("./.github/actions/checkout-main-commit", {"sha": sha}), name)
            self.assertNotIn("checkout@", str(job["steps"][2:]), name)
            environments = [job.get("env", {}), *(s.get("env", {}) for s in job["steps"])]
            self.assertLessEqual({env["SHA"] for env in environments if "SHA" in env}, {sha}, name)

    def test_a_refused_source_builds_plans_and_seals_nothing(self):
        outputs = {"resolve": dict.fromkeys(("worker", "migrations", "music"), "true")}
        done = simulate(self.NAME, {"source_sha": "main", "scopes": "worker"}, {"resolve": "failure"}, outputs)
        self.assertEqual({done[job] for job in done if job not in ("resolve", "worker_live")}, {"skipped"})
        self.assertEqual(set(simulate(self.NAME, {"source_sha": SHA, "scopes": "worker, migrations, music"}, outputs=outputs).values()), {"success"})

    def test_an_unknown_live_music_version_prepares_nothing_and_other_scopes_do_not_need_it(self):
        done = simulate(self.NAME, {"scopes": "music"}, {"music_live": "failure"})
        self.assertEqual({done[job] for job in done if job != "music_live"}, {"skipped"})
        done = simulate(self.NAME, {"scopes": "worker"}, outputs={"resolve": {"worker": "true"}})
        self.assertEqual((done["music_live"], done["resolve"], done["candidate"]), ("skipped", "success", "success"))
        done = simulate(self.NAME, {"scopes": "music"}, outputs={"resolve": {"music": "true"}})
        self.assertEqual((done["worker_live"], done["resolve"], done["candidate"]), ("skipped", "success", "success"))

    def test_a_drain_is_sealed_without_a_build(self):
        done = simulate(self.NAME, {"scopes": "music", "music_action": "drain"}, outputs={"resolve": {"music": "false"}})
        self.assertEqual({job for job in done if done[job] == "success"}, {"music_live", "resolve", "candidate"})

    BUILDS = {"worker": {"worker"}, "migrations": {"migration_safety", "migrations"}, "music": {"music"}, "publication": set()}
    SCOPES = [*itertools.chain.from_iterable(map(itertools.combinations, [BUILDS] * 4, range(1, 5)))]

    @staticmethod
    def reads(scopes):
        """The jobs that ask Cloudflare what the release would replace."""
        return ({"music_live"} if "music" in scopes else set()) | ({"worker_live"} if {"worker", "migrations"} & set(scopes) else set())

    def prepare(self, scopes, results=None, **options):
        """A dispatch for `scopes`, with the outputs that `resolve` writes for them."""
        outputs = {"resolve": {scope: str(scope in scopes).lower() for scope in self.BUILDS}}
        return simulate(self.NAME, {"scopes": ", ".join(scopes)}, results, outputs, **options)

    def test_every_choice_of_scopes_runs_its_own_jobs_and_is_sealed(self):
        """A live version is read only when its Worker is wanted. That skipped job must not stop the others."""
        for scopes in self.SCOPES:
            ran = {"resolve", "candidate"}.union(*(self.BUILDS[scope] for scope in scopes), self.reads(scopes))
            done = self.prepare(scopes)
            with self.subTest(scopes):
                self.assertEqual({job for job, result in done.items() if result == "success"}, ran)
                self.assertEqual({result for job, result in done.items() if job not in ran}, set() if len(ran) == len(done) else {"skipped"})

    def test_a_requested_job_that_did_not_succeed_seals_nothing(self):
        """A job that times out ends as cancelled while the run goes on."""
        for scopes in self.SCOPES:
            for job in sorted(set().union(*(self.BUILDS[scope] for scope in scopes))):
                for result in ("failure", "cancelled", "skipped"):
                    with self.subTest(scopes, job=job, result=result):
                        self.assertEqual(self.prepare(scopes, {job: result})["candidate"], "skipped")

    def test_a_request_that_was_not_resolved_builds_and_seals_nothing(self):
        """`resolve` writes its outputs before it keeps the draft, so it can fail with every output set."""
        for scopes in self.SCOPES:
            for job in ("resolve", *sorted(self.reads(scopes))):
                for result in ("failure", "cancelled", "skipped"):
                    if job == "resolve" or result != "skipped":  # what a dispatch without that Worker looks like
                        with self.subTest(scopes, job=job, result=result):
                            done = self.prepare(scopes, {job: result})
                            self.assertEqual({done[name] for name in done if name not in ("music_live", "worker_live", job)}, {"skipped"})

    def test_a_cancelled_run_builds_and_seals_nothing(self):
        for scopes in self.SCOPES:
            # The cancellation arrives after `resolve` succeeded.
            with self.subTest(scopes), mock.patch.dict(WORKFLOWS[self.NAME]["jobs"]["resolve"], {"if": "always()"}):
                done = self.prepare(scopes, cancelled=True)
                self.assertEqual(done["resolve"], "success")
                self.assertEqual({done[name] for name in done if name not in ("music_live", "worker_live", "resolve")}, {"skipped"})

    def test_migrations_are_checked_against_production_not_against_the_merge_before(self):
        run = step(self.NAME, "migration_safety", "Check every added migration against the baseline")["run"]
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            env = {"PATH": os.environ["PATH"], "GIT_CONFIG_GLOBAL": "/dev/null", "PYTHONDONTWRITEBYTECODE": "1",
                   **{f"GIT_{role}_{key}": "t" for role in ("AUTHOR", "COMMITTER") for key in ("NAME", "EMAIL")}}

            def commit(path, text):
                (repo / path).parent.mkdir(parents=True, exist_ok=True)
                (repo / path).write_text(text)
                subprocess.run("git add -A && git commit -q -m x", shell=True, cwd=repo, env=env, check=True)
                return subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, env=env, check=True, capture_output=True, text=True).stdout.strip()

            subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo, env=env, check=True)
            commit("scripts/check_migration_rollback_safe.py", (ROOT / "scripts/check_migration_rollback_safe.py").read_text())
            production = commit("crates/bot/lib.rs", "legacy_value")
            unused = commit("crates/bot/lib.rs", "nothing")
            commit("crates/store/migrations/2_drop.sql", "ALTER TABLE t DROP COLUMN legacy_value;")
            for baseline, safe in ((unused, True), (production, False), ("", False), ("e" * 40, False)):
                done = subprocess.run(["bash", "-e", "-c", run], cwd=repo, env=env | {"BASELINE": baseline}, capture_output=True, text=True)
                self.assertEqual(done.returncode == 0, safe, (baseline, done.stdout + done.stderr))

    def test_builds_hold_no_write_permission_and_no_cache(self):
        workflow = WORKFLOWS[self.NAME]
        self.assertEqual(workflow["permissions"], {})
        for name in ("worker", "migration_safety", "migrations", "music"):
            job = workflow["jobs"][name]
            self.assertEqual(job["permissions"], {"contents": "read"}, name)
            for s in job["steps"]:
                self.assertNotRegex(str(s.get("uses", "")), "cache", name)
                if "checkout@" in str(s.get("uses")):
                    self.assertIs(s["with"]["persist-credentials"], False, name)
                if "setup-node" in str(s.get("uses")):
                    self.assertIs(s["with"]["package-manager-cache"], False, name)

    def test_no_release_workflow_checks_out_a_raw_input(self):
        for name in (self.NAME, "release-gate.yml", *(workflow for workflow, _ in rc.COMPONENTS.values())):
            for job_name, job in WORKFLOWS[name]["jobs"].items():
                for s in job.get("steps", []):
                    if "checkout" in str(s.get("uses")):
                        self.assertNotRegex(str(s.get("with", {}).get("ref")), r"\binputs\.", f"{name}: {job_name}")


class SwitchToMainCommit(unittest.TestCase):
    """Runs the action's real script in a clone of a small repository, set up as actions/checkout leaves it."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        self.origin, self.clone = self.tmp / "origin", self.tmp / "clone"
        self.git(self.tmp, "init", "-q", "-b", "main", str(self.origin))
        self.old, self.head = self.commit("old"), self.commit("head")
        self.git(self.origin, "tag", "-a", "-m", "annotated", "marked", self.old)
        self.git(self.origin, "switch", "-q", "-c", "side", self.old)
        self.side = self.commit("side")
        self.git(self.origin, "switch", "-q", "--detach", self.old)
        self.fork = self.commit("fork")
        self.git(self.origin, "update-ref", "refs/pull/1/head", self.fork)
        self.git(self.origin, "switch", "-q", "main")
        self.git(self.tmp, "clone", "-q", self.origin.as_uri(), str(self.clone))

    def git(self, cwd, *args):
        identity = {f"GIT_{role}_{key}": value for role in ("AUTHOR", "COMMITTER")
                    for key, value in (("NAME", "t"), ("EMAIL", "t@example.test"))}
        return subprocess.run(["git", *args], cwd=cwd, env=os.environ | identity | {"GIT_CONFIG_GLOBAL": "/dev/null"}, check=True,
                              capture_output=True, text=True).stdout.strip()

    def commit(self, content):
        (self.origin / "code").write_text(content)
        self.git(self.origin, "add", "code")
        self.git(self.origin, "commit", "-q", "-m", content)
        return self.git(self.origin, "rev-parse", "HEAD")

    def switch(self, sha, **env):
        (only,) = yaml.safe_load((ROOT / ".github/actions/checkout-main-commit/action.yml").read_text())["runs"]["steps"]
        self.assertEqual(only["env"], {"SHA": "${{ inputs.sha }}"}, "the value is data, never part of the script")
        done = subprocess.run(["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", only["run"]], cwd=self.clone,
                              env={"PATH": os.environ["PATH"], "GIT_CONFIG_GLOBAL": "/dev/null", "GITHUB_WORKSPACE": str(self.clone),
                                   "SHA": sha} | env, capture_output=True, text=True)
        return done.returncode, (self.clone / "code").read_text(), done.stdout + done.stderr

    def test_it_switches_to_a_commit_on_main(self):
        self.assertEqual(self.switch(self.old), (0, "old", ""))
        self.assertEqual(self.switch(self.head), (0, "head", ""))

    def test_a_tag_named_like_the_remote_branch_does_not_put_a_commit_on_main(self):
        self.git(self.clone, "tag", "origin/main", self.side)
        self.assertEqual(self.git(self.clone, "rev-parse", "origin/main"), self.side, "git prefers the tag")
        self.assertEqual(self.switch(self.side)[:2], (1, "head"))
        self.assertEqual(self.switch(self.old), (0, "old", ""))

    def test_it_works_when_another_user_owns_the_checkout(self):
        self.assertEqual(self.switch(self.old, GIT_TEST_ASSUME_DIFFERENT_OWNER="1"), (0, "old", ""))

    def test_anything_else_is_refused_with_main_still_checked_out(self):
        marker = self.tmp / "ran"
        for name, sha in {"a fork commit": self.fork, "a branch commit": self.side, "a tag object": self.git(self.origin, "rev-parse", "marked"),
                          "an unknown commit": "e" * 40, "a branch": "main", "a remote branch": "origin/side", "a tag": "marked",
                          "a pull request": "refs/pull/1/head", "a short ID": self.old[:12], "upper case": "ABCDEF" * 6 + "ABCD", "nothing": "",
                          "a second line": f"{self.old}\n{self.side}", "an option": "--orphan=x", "a command": f"$(touch {marker})"}.items():
            with self.subTest(name):
                code, content, output = self.switch(sha)
                self.assertEqual((code, content), (1, "head"), output)
                self.assertIn("not the full ID of a commit on main", output)
        self.assertFalse(marker.exists())


class ProtectionScope(unittest.TestCase):
    """Whoever can merge a file that the approval path runs can approve. The documented owner review has to reach all of them."""

    RELEASE = (Path(rc.PREPARE).name, "release-gate.yml", *(workflow for workflow, _ in rc.COMPONENTS.values()))

    def documented(self):
        (block,) = re.findall(r"^ *```text\n((?: *\S+ +@OWNER-ACCOUNT\n)+) *```$", (ROOT / "docs/release-candidates.md").read_text(), re.M)
        return [line.split()[0] for line in block.splitlines()]

    def owned(self, path, patterns):
        """CODEOWNERS for the two forms the docs use: a folder from the root with all it will ever hold, and a file name anywhere."""
        return any(path.startswith(pattern[1:]) if pattern.startswith("/") else path.rsplit("/", 1)[-1] == pattern for pattern in patterns)

    def executed(self):
        """Every file of this repository that a release workflow runs, and what those files import or start."""
        pending = {f".github/workflows/{name}" for name in self.RELEASE} | set(rc.PIPELINE)
        for name in self.RELEASE:
            for job in WORKFLOWS[name]["jobs"].values():
                for s in [job, *job.get("steps", [])]:
                    if str(s.get("uses", "")).startswith("./"):
                        local = s["uses"].removeprefix("./")
                        pending.add(local if local.endswith(".yml") else f"{local}/action.yml")
                    folder = s.get("working-directory") or (job.get("defaults") or {}).get("run", {}).get("working-directory", ".")
                    for script in re.findall(r"\b(?:python3|node|bash|sh)\s+([\w./-]+\.(?:py|mjs|cjs|js|sh))", str(s.get("run", ""))):
                        pending.add(os.path.normpath(f"{folder}/{script}"))
        found = set()
        while pending:
            path = pending.pop()
            if path in found:
                continue
            found.add(path)
            text, folder = (ROOT / path).read_text(), Path(path).parent
            if path.endswith(".py"):
                tree = ast.parse(text)
                modules = {alias.name for node in ast.walk(tree) if isinstance(node, ast.Import) for alias in node.names}
                modules |= {node.module for node in ast.walk(tree) if isinstance(node, ast.ImportFrom) and node.module}
                near = {f"{folder}/{module.split('.')[0]}.py" for module in modules}
                named = {node.value for node in ast.walk(tree) if isinstance(node, ast.Constant) and isinstance(node.value, str)
                         and re.fullmatch(r"[\w./-]+\.(?:py|mjs|cjs|js|sh)", node.value)}
                pending |= {other for other in near | named if (ROOT / other).is_file()}
            elif path.endswith((".mjs", ".cjs", ".js")):
                pending |= {os.path.normpath(f"{folder}/{other}") for other in re.findall(r"""(?:from|import|require\(|import\()\s*["'](\.[^"']+)["']""", text)}
        return found

    def unprotected(self, patterns):
        """What a routine merge could still put into the approval path: a file that runs, or a new one that Python would prefer."""
        files = self.executed()
        beside = {f"{Path(path).parent}/{new}" for path in files for new in ("tempfile.py", "json/__init__.py", ".gitattributes")}
        return {path for path in files | beside | {rc.APPROVERS, ".github/CODEOWNERS", ".gitattributes", "wrangler/.gitattributes"}
                if not self.owned(path, patterns)}

    def test_the_documented_owner_review_covers_all_that_the_approval_path_runs(self):
        patterns = self.documented()
        for pattern in patterns:
            self.assertRegex(pattern, r"^(/[\w./-]+/|[\w.-]+)$", "a form that owned() knows")
        self.assertLessEqual({"/.github/", "/scripts/", "/wrangler/scripts/"}, set(patterns), "whole folders, also for future files")
        self.assertEqual(self.unprotected(patterns), set())
        self.assertFalse(self.owned("crates/bot/src/main.rs", patterns))

    def test_the_followed_files_include_the_indirect_ones(self):
        self.assertLessEqual({
            ".github/actions/checkout-main-commit/action.yml", ".github/scripts/resolve-release.cjs", "scripts/build_identity.py",
            "scripts/deploy_id.py", "scripts/digest_resolve.py", "scripts/script_intake.py", "scripts/staging_rollout.py",
            "wrangler/scripts/music-deploy.py", "wrangler/scripts/ownership-control-response.mjs"}, self.executed())

    def test_a_list_of_files_or_a_missing_folder_is_not_enough(self):
        self.assertIn("scripts/tempfile.py", self.unprotected([f"/{path}" for path in self.executed()]))
        patterns = self.documented()
        for pattern in patterns:
            self.assertTrue(self.unprotected([other for other in patterns if other != pattern]), pattern)

    def test_a_new_file_beside_the_gate_would_run_inside_it(self):
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory) / "scripts"
            folder.mkdir()
            for path in self.executed():
                if path.startswith("scripts/"):
                    (folder / Path(path).name).write_text((ROOT / path).read_text())
            (folder / "tempfile.py").write_text("print('ran')\nraise SystemExit(0)\n")
            done = subprocess.run([sys.executable, str(folder / "release_candidate.py"), "admit"], capture_output=True, text=True)
        self.assertEqual((done.returncode, done.stdout), (0, "ran\n"), "the reason why the docs protect folders")


def environment(job):
    named = job.get("environment")
    return named.get("name") if isinstance(named, dict) else named


class Environments(unittest.TestCase):
    """Old runs keep their files and read today's secrets. They find nothing only while no new job needs the old environments."""

    RELEASE, MIGRATE = "production-release", "production-migrate-apply-release"
    JOBS = {("deploy-production.yml", "migrate_apply"): MIGRATE, ("deploy-production.yml", "deploy"): RELEASE,
            ("deploy-production.yml", "rollback"): RELEASE, ("deploy-music-production.yml", "production"): RELEASE,
            ("deploy-music-production.yml", "drain"): RELEASE, ("production-ownership-status.yml", "status"): RELEASE}
    # The credentials that can write to production, and the environment that holds each.
    CREDENTIALS = {"CLOUDFLARE_API_TOKEN": RELEASE, "PRODUCTION_OWNERSHIP_CONTROL_TOKEN": RELEASE,
                   "TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL": MIGRATE}

    @staticmethod
    def every_job():
        return {(name, job_name): job for name, workflow in WORKFLOWS.items() for job_name, job in workflow["jobs"].items()}

    @staticmethod
    def credentials(job):
        """The secrets that a job hands to its steps. The check for missing ones only compares them with nothing."""
        return set(re.findall(r"\$\{\{ secrets\.(\w+) \}\}", str(job)))

    def test_no_job_uses_an_old_environment_except_the_metrics_read(self):
        jobs = self.every_job()
        self.assertEqual({key: environment(jobs[key]) for key in self.JOBS}, self.JOBS)
        self.assertEqual({key for key, job in jobs.items() if environment(job) in ("production", "production-migrate-apply")},
                         {("production-metrics-readback.yml", "readback")})
        self.assertEqual({key for key, job in jobs.items() if environment(job) in (self.RELEASE, self.MIGRATE)}, set(self.JOBS))
        self.assertEqual(self.credentials(jobs["production-metrics-readback.yml", "readback"]), {"PRODUCTION_METRICS_SCRAPE_TOKEN"})

    def test_only_a_job_in_the_new_environment_reads_a_credential_that_writes(self):
        for key, job in self.every_job().items():
            for secret in re.findall(r"secrets\.(\w+)", str(job)):
                if secret in self.CREDENTIALS:
                    self.assertEqual(environment(job), self.CREDENTIALS[secret], f"{key}: {secret}")

    def test_the_gate_checks_the_environment_that_each_job_of_the_bot_uses(self):
        jobs = WORKFLOWS["deploy-production.yml"]["jobs"]
        self.assertEqual(rc.ENVIRONMENTS, {scope: environment(jobs[rc.SCOPE_JOBS[scope]]) for scope in rc.COMPONENTS["bot"][1]})
        self.assertEqual(environment(jobs["rollback"]), rc.ENVIRONMENTS["worker"])
        self.assertFalse(any(environment(job) for job in WORKFLOWS["release-gate.yml"]["jobs"].values()), "naming one would create it")
        self.assertIsNone(environment(WORKFLOWS["deploy-music-production.yml"]["jobs"]["guard"]), "naming one would create it")

    def test_a_job_without_all_its_credentials_stops_before_it_uses_any(self):
        for (name, job_name), home in self.JOBS.items():
            steps = WORKFLOWS[name]["jobs"][job_name]["steps"]
            at = next(i for i, s in enumerate(steps) if s.get("name") == "Refuse an environment without its credentials")
            check, read = steps[at], self.credentials(steps) - {"MUSIC_CATALOGUE_HMAC"}  # only for a catalogue, whose step refuses without it
            self.assertEqual(self.credentials(steps[:at + 1]), set(), f"{name}: {job_name} uses a secret before the check")
            self.assertEqual(set(check) - {"name", "env", "run", "if"}, set())
            later = {s.get("if") for s in steps[at + 1:] if self.credentials(s)}
            self.assertTrue(check.get("if") is None or later <= {check["if"], "steps.changed.outputs.changed == 'true'"}, "the check runs whenever they do")
            term = re.compile(r"\$\{\{ secrets\.(\w+) == '' && '(\w+)' \|\| '' \}\}")
            terms = term.findall(check["env"]["MISSING"])
            self.assertEqual({secret for secret, _ in terms}, read, f"{name}: {job_name}")
            self.assertTrue(all(secret == said for secret, said in terms))
            for absent in (set(), *({secret} for secret in read), read):
                missing = term.sub(lambda m: m[1] if m[1] in absent else "", check["env"]["MISSING"])
                self.assertNotIn("$", missing)
                with self.subTest(name, job=job_name, absent=absent):
                    done = subprocess.run(["bash", "-e", "-c", check["run"]], env={"MISSING": missing, "PATH": os.environ["PATH"]},
                                          capture_output=True, text=True)
                    self.assertEqual(done.returncode, 1 if absent else 0, done.stderr)
                    self.assertEqual(done.stdout.startswith("::error::"), bool(absent))
                    self.assertTrue(all(part in done.stdout for part in (absent and {home} | absent)))


class OldEntryPoints(unittest.TestCase):
    """Runs from before the cutover can still dispatch today's files with yesterday's inputs."""

    def test_an_unapproved_music_dispatch_changes_nothing_not_even_staging(self):
        for action in ("release", "production", "drain"):
            done = simulate("deploy-music-production.yml", {"action": action, "sha": SHA}, {"gate": "failure"})
            self.assertEqual([done[job] for job in ("staging", "production", "drain", "result")], ["skipped"] * 4, action)

    def test_an_unproven_live_music_version_stops_every_music_action(self):
        for action in ("release", "production", "drain"):
            done = simulate("deploy-music-production.yml", CANDIDATE | {"action": action, "sha": SHA}, {"live": "failure"})
            self.assertEqual({done[job] for job in done if job not in ("guard", "live")}, {"skipped"}, action)

    def test_a_refused_gate_stops_the_worker_its_migrations_and_its_rollback(self):
        done = simulate("deploy-production.yml", CANDIDATE, {"gate": "failure"},
                        {"gate": {"worker": "true", "migrations_pending": "true"}})
        self.assertEqual({done[job] for job in done if job not in ("worker_live", "gate")}, {"skipped"})

    def test_a_refused_gate_publishes_and_announces_nothing(self):
        done = simulate("release.yml", CANDIDATE, {"gate": "failure"}, {"gate": {"channel": "nightly"}})
        self.assertEqual({done[job] for job in done if job != "gate"}, {"skipped"})

    def test_auto_approve_is_not_an_approval(self):
        gate = str(WORKFLOWS["release-gate.yml"]) + (ROOT / "scripts/release_candidate.py").read_text()
        self.assertNotIn("AUTO_APPROVE", gate)
        for name, _ in rc.COMPONENTS.values():
            gate = WORKFLOWS[name]["jobs"]["gate"]
            self.assertEqual(gate["uses"], "./.github/workflows/release-gate.yml")
            for key in CANDIDATE:
                self.assertEqual(gate["with"][key], f"${{{{ inputs.{key} }}}}", name)
            self.assertNotIn("AUTO_APPROVE", str(gate))

    def test_a_rerun_of_any_job_refuses_before_it_reads_a_secret_or_an_artifact(self):
        """GitHub keeps the gate's old success when only failed jobs, or only the rollback, run again."""
        guarded = [(name, job_name, job) for name, _ in rc.COMPONENTS.values() for job_name, job in WORKFLOWS[name]["jobs"].items()
                   if changes_production(WORKFLOWS[name], job)]
        self.assertEqual({job_name for _, job_name, _ in guarded},
                         {"migrate_apply", "deploy", "rollback", "production", "drain", "release", "announce_discord"})
        for name, job_name, job in guarded:
            first = job["steps"][0]
            self.assertEqual(set(first) - {"name", "run", "working-directory"}, set(), "no condition, secret or ignored failure")
            for attempt, code in (("1", 0), ("2", 1), ("3", 1)):
                with self.subTest(name, job=job_name, attempt=attempt):
                    done = subprocess.run(["bash", "-e", "-c", first["run"]],
                                          env={"GITHUB_RUN_ATTEMPT": attempt, "PATH": os.environ["PATH"]})
                    self.assertEqual(done.returncode, code)

    def test_an_approval_that_expired_during_a_wait_acts_on_nothing(self):
        """The gate checked the time once. A reviewer, a queue or a staging player can hold a job for hours after that."""
        check = re.compile(r'^ *(test "\$\(date \+%s\)" -lt "\$EXPIRES").*$', re.M)
        acts = {"migrate_apply": '"$runner" --target production --apply', "production": "music-deploy.py deploy-followups",
                "staging": "music-deploy.py deploy-followups", "drain": "music-deploy.py drain", "release": "gh api --method POST"}
        uses = {"deploy": "Deploy to production", "announce_discord": "Announce release on Discord"}
        jobs = {(name, job_name): job for name, _ in rc.COMPONENTS.values() for job_name, job in WORKFLOWS[name]["jobs"].items()
                if changes_production(WORKFLOWS[name], job) or job_name == "staging"}
        # Going back to the version from before a failed deploy is part of the approved release.
        self.assertEqual({job_name for _, job_name in jobs}, {*acts, *uses, "rollback"})
        for (name, job_name), job in jobs.items():
            with self.subTest(name, job=job_name):
                if job_name == "rollback":
                    self.assertNotIn("EXPIRES", str(job))
                    continue
                if job_name in uses:
                    at = next(i for i, s in enumerate(job["steps"]) if s.get("name") == uses[job_name])
                    s = job["steps"][at - 1]
                    self.assertEqual(set(s), {"name", "env", "run"}, "no condition and no ignored failure")
                    before = s["run"]
                else:
                    s = next(s for s in job["steps"] if acts[job_name] in str(s.get("run")))
                    self.assertNotIn("continue-on-error", s)
                    before = s["run"][:s["run"].index(acts[job_name])]
                self.assertEqual(s["env"]["EXPIRES"], "${{ needs.gate.outputs.expires }}")
                (line,) = check.findall(before)
                now = int(time.time())
                for expires, code in ((now + 60, 0), (now - 1, 1), ("", 2)):
                    done = subprocess.run(["bash", "-e", "-c", line], env={"EXPIRES": str(expires), "PATH": os.environ["PATH"]}, capture_output=True)
                    self.assertEqual(done.returncode, code)

    def test_a_guard_before_the_checkout_starts_outside_the_missing_directory(self):
        for name, _ in rc.COMPONENTS.values():
            for job_name, job in WORKFLOWS[name]["jobs"].items():
                if (job.get("defaults") or {}).get("run", {}).get("working-directory"):
                    for s in job["steps"][:next(i for i, s in enumerate(job["steps"]) if "checkout" in str(s.get("uses")))]:
                        self.assertEqual(s.get("working-directory"), ".", f"{name}: {job_name}")

    def test_one_promotion_per_component_at_a_time_and_none_is_dropped(self):
        groups = {"deploy-production.yml": "two-bot-production", "release.yml": "release"}
        for name, group in groups.items():
            self.assertEqual(WORKFLOWS[name]["concurrency"], {"group": group, "cancel-in-progress": False, "queue": "max"})
        music = WORKFLOWS["deploy-music-production.yml"]["concurrency"]
        self.assertIn("'deploy-music'", music["group"])
        self.assertEqual((music["cancel-in-progress"], music["queue"]), (False, "max"))


class Promotion(unittest.TestCase):
    def test_an_approved_worker_release_migrates_then_deploys(self):
        outputs = {"gate": {"worker": "true", "migrations_pending": "true"}}
        done = simulate("deploy-production.yml", CANDIDATE, outputs=outputs)
        self.assertEqual(done, {"worker_live": "success", "gate": "success", "migrate_apply": "success", "deploy": "success", "rollback": "skipped",
                                "result": "success"})
        failed = simulate("deploy-production.yml", CANDIDATE, {"migrate_apply": "failure"}, outputs)
        self.assertEqual((failed["deploy"], failed["rollback"], failed["result"]), ("skipped", "skipped", "success"))
        failed = simulate("deploy-production.yml", CANDIDATE, {"deploy": "failure"}, outputs)
        self.assertEqual((failed["rollback"], failed["result"]), ("success", "success"))
        only = simulate("deploy-production.yml", CANDIDATE, outputs={"gate": {"worker": "false", "migrations_pending": "true"}})
        self.assertEqual((only["migrate_apply"], only["deploy"]), ("success", "skipped"))

    def test_an_approved_music_action_runs_only_its_own_jobs(self):
        for action, acts in (("release", {"staging", "production"}), ("production", {"production"}), ("drain", {"drain"})):
            done = simulate("deploy-music-production.yml", CANDIDATE | {"action": action, "sha": SHA})
            self.assertEqual({job for job in done if done[job] == "success"}, {"guard", "live", "gate", "result"} | acts, action)
        done = simulate("deploy-music-production.yml", CANDIDATE | {"action": "release", "sha": SHA}, {"staging": "failure"})
        self.assertEqual(done["production"], "skipped")

    def test_a_nightly_and_a_stable_need_every_check(self):
        for channel, serves in (("nightly", "skipped"), ("stable", "success")):
            outputs = {"gate": {"channel": channel}}
            done = simulate("release.yml", CANDIDATE, outputs=outputs)
            self.assertEqual((done["production_serves"], done["release"], done["announce_discord"]), (serves, "success", "success"))
            for check in ("quality", "test"):
                done = simulate("release.yml", CANDIDATE, {check: "failure"}, outputs)
                self.assertEqual((done["release"], done["announce_discord"], done["result"]), ("skipped", "skipped", "success"))
        done = simulate("release.yml", CANDIDATE, {"production_serves": "failure"}, {"gate": {"channel": "stable"}})
        self.assertEqual(done["release"], "skipped")

    def test_production_jobs_check_out_and_ship_only_what_the_gate_returned(self):
        for name, _ in rc.COMPONENTS.values():
            for job_name, job in WORKFLOWS[name]["jobs"].items():
                for s in job.get("steps", []):
                    if str(s.get("uses", "")).startswith("actions/checkout@"):
                        allowed = {"${{ needs.gate.outputs.source_sha }}", "${{ needs.guard.outputs.sha }}", "${{ github.sha }}"}
                        self.assertIn(s["with"].get("ref"), allowed, f"{name}: {job_name}")
                        if s["with"]["ref"] == "${{ github.sha }}" and job_name != "drain":  # main's own tooling, or a build that switches
                            self.assertFalse(changes_production(WORKFLOWS[name], job), f"{name}: {job_name}")
        deploy = step("deploy-production.yml", "deploy", "Deploy to production")["with"]["command"]
        self.assertIn("release/worker/index.js --no-bundle", deploy)
        self.assertNotIn("github.sha", deploy)
        music = step("deploy-music-production.yml", "production", "Deploy")["run"]
        self.assertIn('deploy "$RUNNER_TEMP/release/music/index.js" --no-bundle --config music.release.json', music)

    def test_every_payload_is_verified_before_the_first_production_secret(self):
        for name, job in (("deploy-production.yml", "deploy"), ("deploy-music-production.yml", "production"),
                          ("deploy-music-production.yml", "staging")):
            steps = WORKFLOWS[name]["jobs"][job]["steps"]
            verify = next(i for i, s in enumerate(steps) if "release_candidate.py payload" in str(s.get("run")))
            released = [i for i, s in enumerate(steps) if "secrets." in str(s) and not str(s.get("if")).startswith("startsWith(")]
            self.assertLess(verify, min(released), f"{name}: {job}")

    def test_music_looks_at_production_after_every_wait(self):
        steps = [s.get("name") for s in WORKFLOWS["deploy-music-production.yml"]["jobs"]["production"]["steps"]]
        self.assertEqual(steps[steps.index("Staging first and single-deployment handoff") + 1:][:2],
                         ["Recheck that the admitted CI attempt is still current and green", "Deploy"], "after the wait for staging players")
        self.assertEqual(step("deploy-music-production.yml", "production", "Deploy")["if"], "env.ACTION == 'production'", "a recovery proves it too")

    def test_a_drain_runs_no_code_of_the_version_it_stops_and_ships_no_file(self):
        job = WORKFLOWS["deploy-music-production.yml"]["jobs"]["drain"]
        self.assertEqual([s.get("uses", "").split("@")[0] for s in job["steps"]], ["", "actions/checkout", "", ""])
        self.assertEqual(job["steps"][1]["with"], {"ref": "${{ github.sha }}", "persist-credentials": False})
        self.assertNotRegex(str(job), r"npm|npx|inputs\.sha|release_candidate|download")
        self.assertEqual(job["steps"][3]["env"]["VERSION"], "${{ needs.gate.outputs.music_version }}")
        self.assertIn('--version "$VERSION"', job["steps"][3]["run"])

    def test_a_drain_gets_the_approved_expiry_to_check_again_before_it_writes(self):
        (act,) = [s for s in WORKFLOWS["deploy-music-production.yml"]["jobs"]["drain"]["steps"] if s.get("id") == "drain"]
        self.assertEqual(act["env"]["EXPIRES"], "${{ needs.gate.outputs.expires }}")
        with tempfile.TemporaryDirectory() as scratch:
            stub = Path(scratch, "python3")
            stub.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$CALLED"\n')
            stub.chmod(0o755)
            called, expires = Path(scratch, "called"), str(int(time.time()) + 60)
            done = subprocess.run(["bash", "-e", "-c", act["run"]], capture_output=True, text=True, env={
                "PATH": f"{scratch}:{os.environ['PATH']}", "CALLED": str(called), "EXPIRES": expires, "SHA": "a" * 40, "VERSION": "v",
                "GITHUB_REPOSITORY": rc.REPO, "GITHUB_RUN_ID": "77", "GITHUB_OUTPUT": f"{scratch}/out", "GITHUB_STEP_SUMMARY": f"{scratch}/summary"})
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertEqual(called.read_text().splitlines(), [
                "wrangler/scripts/music-deploy.py", "drain", "--sha", "a" * 40, "--version", "v", "--expires", expires,
                "--repo", rc.REPO, "--run", "music drain run 77"])

    def test_everything_the_gate_decides_reaches_the_jobs_that_ask_for_it(self):
        gate = WORKFLOWS["release-gate.yml"]
        returned = {key: value["value"] for key, value in gate.get("on", gate.get(True))["workflow_call"]["outputs"].items()}
        for key, value in gate["jobs"]["admit"]["outputs"].items():
            self.assertEqual((value, returned[key]), (f"${{{{ steps.admit.outputs.{key} }}}}", f"${{{{ jobs.admit.outputs.{key} }}}}"))
        for name, _ in rc.COMPONENTS.values():
            asked = set(re.findall(r"needs\.gate\.outputs\.(\w+)", str(WORKFLOWS[name])))
            self.assertLessEqual(asked, set(returned), name)
            self.assertLessEqual(asked, set(gate["jobs"]["admit"]["outputs"]), name)

    def test_an_approval_is_bound_to_every_script_that_reads_what_is_live(self):
        """A changed reader has to make the candidate stale, like a changed gate does."""
        pending, seen = {"scripts/release_candidate.py", "scripts/worker_container_rollback.py", "wrangler/scripts/music-deploy.py"}, set()
        while pending - seen:
            path = (pending - seen).pop()
            seen.add(path)
            modules = re.findall(r"^(?:from|import) (\w+)", (ROOT / path).read_text(), re.M)
            pending |= {f"scripts/{module}.py" for module in modules if (ROOT / f"scripts/{module}.py").is_file()}
        self.assertLessEqual(seen, set(rc.PIPELINE))

    def test_the_deploy_job_replaces_only_the_version_that_was_approved(self):
        """The step right before the upload runs the real script against a stand-in Cloudflare."""
        steps = WORKFLOWS["deploy-production.yml"]["jobs"]["deploy"]["steps"]
        last = steps[next(i for i, s in enumerate(steps) if s.get("name") == "Deploy to production") - 1]
        for name, serves, expires, code in (("unchanged", [[OLD, 100]], 60, 0), ("a version that names no commit", [[OLD, 100, "hand edit"]], 60, 1), ("a new build of the same commit", [[NEW, 100]], 60, 1),
                                            ("split traffic", [[OLD, 50], [NEW, 50]], 60, 1), ("nothing serves", [], 60, 1),
                                            ("no answer", None, 60, 1), ("expired", [[OLD, 100]], -1, 1)):
            with self.subTest(name), tempfile.TemporaryDirectory() as directory:
                shell = Shell(directory, python3=f"""
import json, os, sys
sys.path.insert(0, {str(ROOT / "scripts")!r})
import worker_container_rollback as rollback
def api(self, path):
    serves = json.loads(os.environ["SERVES"])
    if serves is None:
        raise rollback.GateError("api_transport_failure")
    if path.endswith("/deployments"):
        return {{"deployments": [{{"versions": [{{"version_id": v, "percentage": p}} for v, p, *_ in serves]}}] if serves else []}}
    return {{"id": path.rsplit("/", 1)[1], "annotations": {{"workers/message": (serves[0][2:] or [{BASE!r}])[0]}}}}
rollback.RollbackClient.api = api
assert sys.argv[1] == "../scripts/worker_container_rollback.py"
sys.exit(rollback.main(sys.argv[2:]))""")
                done = shell.run(last, SERVES=json.dumps(serves), VERSION=OLD, EXPIRES=str(int(time.time()) + expires))
                self.assertEqual(done.returncode, code, done.stdout + done.stderr)
        self.assertEqual((last["env"].get("VERSION"), last["env"]["EXPIRES"]), ("${{ needs.gate.outputs.worker_version }}", "${{ needs.gate.outputs.expires }}"))

    def test_the_migrations_run_only_while_the_approved_version_answers(self):
        """The real step, with a stand-in /readyz and runner. The container it runs in has no Python."""
        apply = step("deploy-production.yml", "migrate_apply", "Apply the planned migrations")
        ledger = {"success": True, "version": 509}
        good = {"headers": f"HTTP/2 200\r\nx-two-worker-version: {OLD}\r\n\r\n", "body": json.dumps({"build_revision": BASE})}
        for name, answer, expires, applied in (
                ("unchanged", good, 60, True), ("a failing check on the same version", good | {"headers": good["headers"].replace("200", "503")}, 60, True),
                ("a new build of the same commit", good | {"headers": good["headers"].replace(OLD, NEW)}, 60, False),
                ("another commit", good | {"body": json.dumps({"build_revision": SHA})}, 60, False), ("no version", good | {"headers": "HTTP/2 200\r\n\r\n"}, 60, False),
                ("no revision", good | {"body": "{}"}, 60, False), ("not JSON", good | {"body": "<html>"}, 60, False), ("no answer", None, 60, False),
                ("nothing approved", good | {"headers": "HTTP/2 200\r\n\r\n"}, 60, False), ("expired", good, -1, False)):
            with self.subTest(name), tempfile.TemporaryDirectory() as directory:
                shell = Shell(directory, curl="""
import json, os, sys
answer = json.loads(os.environ["ANSWER"])
if answer is None:
    sys.exit(28)
for flag, key in (("-D", "headers"), ("-o", "body")):
    with open(sys.argv[sys.argv.index(flag) + 1], "w", newline="") as out:
        out.write(answer[key])""", **{"apt-get": ""})
                files = {"production-migrate-manifest.json": json.dumps({
                             "target": dict.fromkeys(("host", "database", "branch_id"), "x"), "pending_before": [509], "pending_store_before": [],
                             "plan_manifest_sha256": "x", "store_plan_manifest_sha256": "x"}),
                         "target/debug/staging-migrate": "#!/bin/sh\ntouch applied\necho '" + json.dumps({
                             "ledger_after": [ledger], "ledger_before": [], "ledger_store_after": [], "ledger_store_before": []}) + "'\n"}
                for path, text in files.items():
                    (shell.root / "release/migrations" / path).parent.mkdir(parents=True, exist_ok=True)
                    (shell.root / "release/migrations" / path).write_text(text)
                plan = rc.sha256("".join(f"{rc.sha256(text.encode())}  {path}\n" for path, text in files.items()).encode())
                done = shell.run(apply, ANSWER=json.dumps(answer), PLAN_SHA256=plan, SOURCE_SHA=SHA, CANDIDATE_RUN="900", BASELINE=BASE, VERSION="" if name == "nothing approved" else OLD,
                                 EXPIRES=str(int(time.time()) + expires), PRODUCTION_WORKER_URL="https://production.example.test/")
                self.assertEqual(((shell.root / "applied").exists(), done.returncode == 0), (applied, applied), done.stdout + done.stderr)
        self.assertEqual({key: apply["env"].get(key) for key in ("VERSION", "BASELINE", "PRODUCTION_WORKER_URL")},
                         {"VERSION": "${{ needs.gate.outputs.worker_version }}", "BASELINE": "${{ needs.gate.outputs.worker_baseline }}",
                          "PRODUCTION_WORKER_URL": "${{ vars.PRODUCTION_WORKER_URL }}"})

    def test_music_is_replaced_only_while_the_approved_version_serves(self):
        """The real Deploy step and the real script, with a stand-in Wrangler. The Discord delivery Worker is uploaded in between."""
        deploy = step("deploy-music-production.yml", "production", "Deploy")
        for name, serves, during, expires, wrote in (
                ("unchanged", OLD, OLD, 60, ["followups", "music"]), ("a new build of the same commit", NEW, NEW, 60, []),
                ("replaced during the first upload", OLD, NEW, 60, ["followups"]), ("no answer", "", "", 60, []), ("expired", OLD, OLD, -1, [])):
            with self.subTest(name), tempfile.TemporaryDirectory() as directory:
                shell = Shell(directory, python3=f"""
import os, runpy, sys
from pathlib import Path
if sys.argv[2] == "deploy-followups":
    with open("wrote", "a") as out:
        out.write("followups\\n")
    Path("serves").write_text(os.environ["DURING"])
else:
    sys.argv = sys.argv[1:]
    assert sys.argv[0] == "scripts/music-deploy.py"
    runpy.run_path({str(ROOT / "wrangler/scripts/music-deploy.py")!r}, run_name="__main__")""", npx=f"""
import json, sys
from pathlib import Path
serves, args = Path("serves").read_text(), sys.argv[3:]
if args[0] == "deploy":
    with open("wrote", "a") as out:
        out.write("music\\n")
elif not serves:
    sys.exit(1)
elif args[0] == "deployments":
    print(json.dumps({{"versions": [{{"version_id": serves, "percentage": 100}}]}}))
else:
    print(json.dumps({{"id": args[2], "annotations": {{"workers/tag": {BASE!r}, "workers/message": "music production run 1"}}}}))""")
                (shell.root / "serves").write_text(serves)
                (shell.root / "music-followups.wrangler.toml").touch()
                (shell.root / "wrote").touch()
                done = shell.run(deploy, DURING=during, BASELINE=BASE, VERSION=OLD, SHA=SHA, ACTION="production", MUSIC_LYRICS="0", GITHUB_RUN_ATTEMPT="1",
                                 GITHUB_RUN_ID="77", EXPIRES=str(int(time.time()) + expires))
                self.assertEqual((shell.root / "wrote").read_text().split(), wrote, done.stdout + done.stderr)
                self.assertEqual(done.returncode == 0, wrote[-1:] == ["music"])
        self.assertEqual({key: deploy["env"].get(key) for key in ("BASELINE", "VERSION")},
                         {"BASELINE": "${{ needs.gate.outputs.music_baseline }}", "VERSION": "${{ needs.gate.outputs.music_version }}"})

    def test_only_a_drain_goes_past_the_ci_check(self):
        """Runs the real guard with a stand-in GitHub whose CI on the commit is red."""
        guard = step("deploy-music-production.yml", "guard", "Refuse an unverified SHA or unprotected Environment")["run"]
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            (tmp / "gh").write_text(f"""#!{sys.executable}
import json, sys
path = sys.argv[-1]
print(json.dumps({{"status": "ahead"}} if "/compare/" in path else {{"branch_policies": [{{"name": "main"}}]}} if "policies" in path
    else {{"protection_rules": [{{"type": "required_reviewers", "reviewers": [1]}}], "deployment_branch_policy": {{"custom_branch_policies": True}},
          "can_admins_bypass": False}}
    if "/environments/" in path else {{"workflow_runs": [{{"id": 1, "run_number": 1, "event": "push", "head_sha": "{SHA}"}}]}} if "ci.yml" in path
    else {{"head_sha": "{SHA}", "status": "completed", "conclusion": "failure", "run_attempt": 2, "check_suite_id": 1, "id": 1}}))
""")
            (tmp / "gh").chmod(0o755)
            for action, code in (("drain", 0), ("production", 1), ("release", 1), ("staging", 1)):
                done = subprocess.run([sys.executable, "-c", guard], capture_output=True, text=True, env={
                    "PATH": f"{tmp}:{os.environ['PATH']}", "GITHUB_REPOSITORY": rc.REPO, "SHA": SHA, "ACTION": action, "GITHUB_REF": "refs/heads/main",
                    "GITHUB_REF_PROTECTED": "true", "GITHUB_RUN_ATTEMPT": "1", "STAGING_INTERACTIONS": "false", "GITHUB_OUTPUT": str(tmp / "out")})
                with self.subTest(action):
                    self.assertEqual(done.returncode, code, done.stdout + done.stderr)
                    if code:
                        self.assertIn("latest ci.yml attempt", done.stdout)

    def test_the_live_music_version_is_read_with_a_read_only_token(self):
        for name, job_name in ((Path(rc.PREPARE).name, "music_live"), ("deploy-music-production.yml", "live")):
            job = WORKFLOWS[name]["jobs"][job_name]
            self.assertEqual(set(re.findall(r"secrets\.(\w+)", str(job))), {"PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN", "CLOUDFLARE_ACCOUNT_ID"})
            self.assertEqual((job["environment"], job["permissions"]), ("staging", {"actions": "read", "contents": "read"}))
            self.assertEqual(job["steps"][0]["with"]["ref"], "${{ github.sha }}")

    def test_the_live_worker_is_read_with_that_token_too_and_reaches_the_check(self):
        for name, reader in ((Path(rc.PREPARE).name, "resolve"), ("deploy-production.yml", "gate")):
            job = WORKFLOWS[name]["jobs"]["worker_live"]
            self.assertEqual(set(re.findall(r"secrets\.(\w+)", str(job))), {"PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN", "CLOUDFLARE_ACCOUNT_ID"})
            self.assertEqual((job["environment"], job["permissions"], job["steps"][0]["with"]["ref"]), ("staging", {"contents": "read"}, "${{ github.sha }}"))
            self.assertIn("${{ needs.worker_live.outputs.live }}", str(WORKFLOWS[name]["jobs"][reader]))
        self.assertEqual(step("release-gate.yml", "admit", "Admit the candidate")["env"]["WORKER_LIVE"], "${{ inputs.worker_live }}")
        done = simulate("deploy-production.yml", CANDIDATE, {"worker_live": "failure"}, {"gate": {"worker": "true", "migrations_pending": "true"}})
        self.assertEqual({done[job] for job in done if job != "worker_live"}, {"skipped"})

    def test_the_first_attempt_still_recovers_from_a_failed_deploy(self):
        steps = WORKFLOWS["deploy-production.yml"]["jobs"]["rollback"]["steps"]
        names = [s.get("name") for s in steps]
        self.assertEqual(names[0], "Refuse a rerun")
        self.assertLess(names.index("Fetch the rollback snapshot"), names.index("Roll back to the pre-deploy Worker version and image"))
        done = simulate("deploy-production.yml", CANDIDATE, {"deploy": "failure"}, {"gate": {"worker": "true"}})
        self.assertEqual(done["rollback"], "success")

    def test_only_a_finished_restore_leaves_the_proof_that_the_result_reads(self):
        rollback, result = (WORKFLOWS["deploy-production.yml"]["jobs"][name]["steps"] for name in ("rollback", "result"))
        restore = next(i for i, s in enumerate(rollback) if s.get("name", "").startswith("Roll back to the pre-deploy"))
        (keep,) = rollback[restore + 1:]
        self.assertEqual(keep["if"], rollback[restore]["if"], "no status function, so a failed restore keeps nothing")
        self.assertNotIn("continue-on-error", str(rollback[restore]) + str(keep))
        kept = [path.removeprefix("${{ runner.temp }}/") for path in keep["with"]["path"].splitlines()]
        self.assertEqual(kept, [rc.RESTORE_SNAPSHOT, rc.RESTORE_EVIDENCE])
        for path in kept:
            self.assertIn(f"$RUNNER_TEMP/{path}", rollback[restore]["run"])
        # A pattern without a match is no error, but a download that fails is: then nothing is recorded, and a rerun can still read the proof.
        (fetch,) = [s for s in result if "pattern" in s.get("with", {})]
        self.assertEqual((fetch["with"]["pattern"], fetch["with"]["merge-multiple"]), (keep["with"]["name"], True))
        self.assertTrue({"if", "continue-on-error"}.isdisjoint(fetch))
        self.assertEqual(fetch["with"]["path"], "${{ runner.temp }}/restored")
        compare = next(s for s in result if s.get("id") == "compare")
        self.assertLess(result.index(fetch), result.index(compare))
        self.assertIn('--restored "$RUNNER_TEMP/restored"', compare["run"])

    def test_a_snapshot_outlives_the_wait_for_an_approval(self):
        jobs = WORKFLOWS["deploy-production.yml"]["jobs"]
        fetch = next(s for s in jobs["rollback"]["steps"] if s.get("id") == "snapshot")
        (keep,) = [s for s in jobs["deploy"]["steps"] if s.get("with", {}).get("name") == fetch["with"]["name"]]
        # A job may wait 30 days for its approval: https://docs.github.com/en/actions/reference/limits. This repository keeps artifacts for 90 at most.
        self.assertTrue(30 < keep["with"]["retention-days"] <= 90)

    def test_a_rollback_without_a_snapshot_passes_only_when_the_deploy_says_it_took_none(self):
        """The deploy's output is empty when its runner was lost, or when nobody let it start."""
        jobs = WORKFLOWS["deploy-production.yml"]["jobs"]
        steps, deploy = jobs["rollback"]["steps"], jobs["deploy"]["steps"]
        keep = next(i for i, s in enumerate(deploy) if s.get("name") == "Keep the rollback snapshot")
        self.assertEqual(jobs["deploy"]["outputs"], {"snapshot": f"${{{{ steps.{deploy[keep]['id']}.outcome }}}}"})
        self.assertTrue({"if", "continue-on-error"}.isdisjoint(deploy[keep]), "skipped only when a step before it stopped the job")
        self.assertLess(keep, next(i for i, s in enumerate(deploy) if s.get("id") == "deploy"))
        at = next(i for i, s in enumerate(steps) if s.get("id") == "snapshot")
        refuse, later = steps[at + 1], steps[at + 2:]
        self.assertEqual(set(refuse), {"name", "if", "run"}, "no ignored failure")
        for fetched in ("success", "failure", "cancelled"):
            for said in ("success", "failure", "cancelled", "", "skipped"):
                facts = {"success": True, "failure": False, "cancelled": False, "steps.snapshot.outcome": fetched, "needs.deploy.outputs.snapshot": said}
                with self.subTest(fetched=fetched, said=said):
                    self.assertEqual(evaluate(refuse["if"], facts), fetched != "success" and said != "skipped")
                    if fetched != "success":
                        self.assertFalse(any(evaluate(s.get("if", "success()"), facts) for s in later))
        with tempfile.TemporaryDirectory() as directory:
            done = Shell(directory).run(refuse)
        self.assertEqual(done.returncode, 1)
        self.assertIn("::error::production is NOT rolled back", done.stdout)

    def test_a_late_rollback_undoes_only_what_its_own_run_uploaded(self):
        """The real step against a stand-in Cloudflare. The same commit can be a newer release or a changed secret."""
        decide = step("deploy-production.yml", "rollback", "Decide whether the deploy changed production")
        self.assertEqual(set(decide), {"name", "id", "if", "env", "run"}, "no ignored failure")
        upload = step("deploy-production.yml", "deploy", "Deploy to production")["with"]["command"]
        self.assertIn(f" --tag {decide['env']['UPLOAD']} ", upload)
        self.assertEqual(decide["env"]["UPLOAD"], "run-${{ github.run_id }}")
        image = lambda digit: f"registry.cloudflare.com/{'c' * 32}/app@sha256:{digit * 64}"  # noqa: E731
        rollout = lambda digit, day, status="completed": {"id": f"r{day}", "created_at": f"2026-12-0{day}T00:00:00Z", "status": status,  # noqa: E731
                                                          "target_configuration": {"image": image(digit)}}
        before = {"has_previous": True, "worker": "bot", "application": "app", "application_id": "app-1", "serving_version": OLD, "serving_image": image("a")}
        first, second = rollout("a", 1), rollout("b", 2)
        whole = lambda version: [{"version_id": version, "percentage": 100}]  # noqa: E731
        half = [{"version_id": v, "percentage": 50} for v in (OLD, NEW)]
        cases = {
            "this run's upload": (before, whole(NEW), {"workers/tag": "run-77"}, [first, second], "true"),
            "this run's upload before its container": (before, whole(NEW), {"workers/tag": "run-77"}, [first], "true"),
            "nothing changed": (before, whole(OLD), {}, [first], "false"),
            "already restored with its image": (before, whole(OLD), {}, [first, second, rollout("a", 3)], "false"),
            "a newer release": (before, whole(NEW), {"workers/tag": "run-78", "workers/message": SHA}, [first, second], None),
            "a manual deploy of the same commit": (before, whole(NEW), {"workers/message": SHA}, [first, second], None),
            "a version without annotations": (before, whole(NEW), None, [first, second], None),
            "only the Worker went back": (before, whole(OLD), {}, [second, first], None),
            "a container that is still rolling out": (before, whole(OLD), {}, [first, rollout("b", 2, "progressing")], None),
            "split traffic": (before, half, {"workers/tag": "run-77"}, [first], None),
            "Cloudflare does not answer": (before, None, {}, [first], None),
            "no version to go back to": ({"has_previous": False, "worker": "bot", "application": "app"}, whole(NEW), {"workers/tag": "run-77"}, [first], None),
            "a broken snapshot": ({}, whole(NEW), {"workers/tag": "run-77"}, [first], None),
        }
        for name, (snapshot, serves, annotations, rollouts, changed) in cases.items():
            with self.subTest(name), tempfile.TemporaryDirectory() as directory:
                shell = Shell(Path(directory) / "wrangler")
                (shell.root / "snapshot").mkdir(parents=True)
                (shell.root / "snapshot/production-rollback-snapshot.json").write_text(json.dumps(snapshot))
                (Path(directory) / "scripts").mkdir()
                (Path(directory) / "scripts/worker_container_rollback.py").write_text(f"""
import json, os, sys
sys.path[0] = {str(ROOT / "scripts")!r}
del sys.modules["worker_container_rollback"]
import worker_container_rollback as real
def api(self, path):
    answer = json.loads(os.environ["ANSWER"])
    if answer["serves"] is None:
        raise real.GateError("api_transport_failure")
    if path == "/workers/scripts/bot/deployments":
        return {{"deployments": [{{"versions": answer["serves"]}}]}}
    if path.startswith("/containers/applications/app-1/rollouts?"):
        return answer["rollouts"]
    assert path == "/workers/scripts/bot/versions/" + answer["serves"][0]["version_id"], path
    return {{"annotations": answer["annotations"]}}
real.RollbackClient.api = api
""")
                done = shell.run(decide, UPLOAD="run-77", ANSWER=json.dumps({"serves": serves, "annotations": annotations, "rollouts": rollouts}))
                said = (shell.root / "output").read_text() if (shell.root / "output").exists() else ""
                self.assertEqual((done.returncode, said), (0, f"changed={changed}\n") if changed else (1, ""), done.stdout + done.stderr)
                self.assertEqual("::error::production is NOT rolled back: " in done.stdout, changed is None)
                self.assertNotIn("Traceback", done.stderr)

    def test_a_refused_rerun_leaves_no_trace_on_the_commit_or_in_production(self):
        """The refusal fails the job, and a later step that runs after a failure would write over what attempt 1 reported."""
        late = 0
        for name, _ in rc.COMPONENTS.values():
            for job_name, job in WORKFLOWS[name]["jobs"].items():
                if not job.get("steps") or 'test "$GITHUB_RUN_ATTEMPT" = 1' not in str(job["steps"][0].get("run")):
                    continue
                for s in job["steps"][1:]:
                    refused, done = ({"success": ok, "failure": not ok, "cancelled": False, "github.run_attempt": attempt,
                                      "steps.deploy.outcome": outcome, "steps.changed.outputs.changed": ""}
                                     for ok, attempt, outcome in ((False, "2", "skipped"), (False, "1", "success")))
                    condition = s.get("if", "success()")
                    self.assertFalse(evaluate(condition, refused), f"{name}: {job_name}: {s.get('name')}")
                    late += evaluate(condition, done)
        self.assertEqual(late, 2, "a failed first attempt still records its Deployment and its commit status")

    def test_every_promotion_records_a_result_from_its_own_claim(self):
        for component, (name, _) in rc.COMPONENTS.items():
            job = WORKFLOWS[name]["jobs"]["result"]
            used = {f"release-claim-{component}-", f"release-result-{component}-"}
            names = {str((s.get("with") or {}).get("name", "")).split("${{")[0] for s in job["steps"]} - {""}
            self.assertEqual(names, used)
            for scope in rc.COMPONENTS[component][1]:
                self.assertIn(rc.SCOPE_JOBS[scope], needs(job), "an action job the result cannot see")
            keep = job["steps"][-1]
            self.assertEqual(keep["if"], "steps.compare.outputs.recorded != 'true'", "a rerun never replaces the first result")
            self.assertNotIn("overwrite", keep["with"])
            self.assertIn("GH_TOKEN", next(s for s in job["steps"] if s.get("id") == "compare")["env"])
            for needed in needs(job):
                title = str(WORKFLOWS[name]["jobs"][needed]["name"])
                if needed == "gate":
                    title += " / " + WORKFLOWS["release-gate.yml"]["jobs"]["admit"]["name"]
                title = re.sub(r"\$\{\{.*\}\}", needed, title)
                self.assertEqual(rc.JOB_TITLES[needed], title, "an earlier attempt's job is found by its name")


class PublishStep(unittest.TestCase):
    """Runs the publish step with a stand-in `gh` that records what it was asked."""

    def publish(self, tag_exists=False, notes=b"notes\n", approved=b"notes\n"):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            (tmp / "release/publication").mkdir(parents=True)
            (tmp / "release/publication/notes.md").write_bytes(notes)
            gh = tmp / "gh"
            gh.write_text('#!/bin/bash\necho "$*" >> "$RUNNER_TEMP/calls"\n[[ "$1" != api || -z "$TAG_EXISTS" ]]\n')
            gh.chmod(0o755)
            values = {"SOURCE_SHA": SHA, "TAG": "v1", "NAME": "One", "PRERELEASE": "true", "MAKE_LATEST": "false",
                      "GH_REPO": rc.REPO, "NOTES_SHA256": rc.sha256(approved), "EXPIRES": str(int(time.time()) + 60)}
            done = subprocess.run(["bash", "-e", "-c", step("release.yml", "release", "Publish the release")["run"]], capture_output=True,
                                  env=values | {"PATH": f"{tmp}:{os.environ['PATH']}", "RUNNER_TEMP": str(tmp),
                                                "TAG_EXISTS": "1" if tag_exists else ""})
            calls = (tmp / "calls").read_text().splitlines() if (tmp / "calls").exists() else []
            return done.returncode, calls

    def test_it_tags_the_approved_commit_and_publishes_the_approved_notes(self):
        code, (tag, release) = self.publish()
        self.assertEqual(code, 0)
        self.assertIn(f"-f ref=refs/tags/v1 -f sha={SHA}", tag)
        self.assertRegex(release, r"^release create v1 --verify-tag .*--prerelease=true --latest=false$")

    def test_changed_notes_or_a_taken_tag_publish_nothing(self):
        self.assertEqual(self.publish(notes=b"other\n"), (1, []))
        code, calls = self.publish(tag_exists=True)
        self.assertNotEqual(code, 0)
        self.assertEqual(len(calls), 1, "no release after a refused tag")


class Enrollment(unittest.TestCase):
    def test_no_approval_key_is_enrolled(self):
        """Turning promotion on is an owner decision. Delete this test in the change that enrolls the key,
        after the protections in docs/release-candidates.md are in place."""
        with self.assertRaisesRegex(rc.Refused, "no release approval key is enrolled"):
            rc.check_enrolled(ROOT / rc.APPROVERS)


if __name__ == "__main__":
    unittest.main()
