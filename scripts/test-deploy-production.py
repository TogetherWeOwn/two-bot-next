#!/usr/bin/env python3

import contextlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path
from typing import Callable, TypedDict, cast

import yaml

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import production_deploy  # noqa: E402

WORKFLOWS = ROOT / ".github" / "workflows"
REMOVED = (
    "deploy-staging.yml", "deploy-production-interrupted.yml", "deploy-production-recovery.yml",
    "production-migrate.yml", "staging-soak.yml", "help-embed-synthetic.yml",
    "staging-container-drill.yml", "staging-rollback-drill.yml", "statbot-capture-budget.yml",
)


def load(name):
    document = yaml.safe_load((WORKFLOWS / name).read_text())
    document["on"] = document.pop(True, document.get("on"))
    return document


Step = TypedDict("Step", {
    "id": str, "name": str, "if": str, "uses": str, "run": str,
    "with": dict[str, str], "continue-on-error": bool,
}, total=False)
DeployJob = TypedDict("DeployJob", {
    "steps": list[Step], "outputs": dict[str, str], "if": str,
    "environment": dict[str, str], "timeout-minutes": int, "runs-on": str,
    "permissions": dict[str, str],
})


class RollbackJob(TypedDict):
    steps: list[Step]


class ProductionJobs(TypedDict):
    deploy: DeployJob
    rollback: RollbackJob


class DeployProduction(unittest.TestCase):
    def setUp(self):
        self.workflow = load("deploy-production.yml")
        self.jobs = cast(ProductionJobs, self.workflow["jobs"])
        self.deploy = self.jobs["deploy"]

    def test_starts_by_hand_only(self):
        triggers = self.workflow["on"]
        self.assertEqual(set(triggers), {"workflow_dispatch"})
        self.assertFalse((triggers["workflow_dispatch"] or {}).get("inputs"), "no SHA or rollback inputs")

    def test_serializes_without_cancelling_a_running_deploy(self):
        self.assertEqual(self.workflow["concurrency"],
                         {"group": "two-bot-production", "cancel-in-progress": False})

    def test_deploy_job_runs_only_from_a_production_tag_in_one_environment(self):
        self.assertIn("startsWith(github.ref, 'refs/tags/production-')", self.deploy["if"])
        self.assertEqual(self.deploy["environment"], {"name": "production"})
        self.assertEqual(self.deploy["timeout-minutes"], 15)
        self.assertEqual(self.deploy["runs-on"], "ubuntu-latest")

    def test_posts_the_deploy_status_last(self):
        step = self.deploy["steps"][-1]
        self.assertIn("deploy / production", step.get("with", {})["script"])
        self.assertEqual(step.get("if"), "always() && steps.deploy.outcome != '' && steps.deploy.outcome != 'skipped'")
        self.assertEqual(self.deploy["permissions"]["statuses"], "write")

    def test_no_manual_gate_or_input_survives(self):
        text = yaml.safe_dump(self.workflow)
        for gone in ("inputs.", "workflow_run", "schedule:", "reviewer", "deploy-staging",
                     "production-soak", "release_plan", "allow_unstaged"):
            self.assertNotIn(gone, text)

    def test_rollback_runs_in_its_own_job_so_a_timeout_cannot_skip_it(self):
        jobs = self.workflow["jobs"]
        self.assertEqual(jobs["rollback"]["needs"], "deploy")
        self.assertNotIn("Roll back", " ".join(step.get("name", "") for step in self.deploy["steps"]))
        self.assertIn("cancelled", jobs["rollback"]["if"])
        upload = next(s for s in self.deploy["steps"] if "upload-artifact" in s.get("uses", ""))
        self.assertIn("run_attempt", upload.get("with", {})["name"], "a rerun must not read an earlier attempt's snapshot")
        download = next(s for s in jobs["rollback"]["steps"] if "download-artifact" in s.get("uses", ""))
        self.assertEqual(download["with"]["name"], "${{ needs.deploy.outputs.snapshot }}")
        self.assertIn("outputs.snapshot != ''", download["if"], "an empty name downloads every artifact")

    def test_migrations_apply_before_the_deploy_job(self):
        jobs = self.workflow["jobs"]
        self.assertIn("migrate_apply", jobs["deploy"]["needs"])
        self.assertEqual(jobs["migrate_apply"]["needs"], ["changes", "migrate_plan", "live_check"])
        self.assertEqual(jobs["migrate_plan"]["environment"], {"name": "production-migrate-plan"})
        self.assertEqual(jobs["migrate_apply"]["environment"], {"name": "production-migrate-apply"})

    def test_a_rerun_checks_its_commit_before_anything_runs(self):
        checkout, check = self.deploy["steps"][:2]
        self.assertIn("actions/checkout@", checkout.get("uses", ""))
        self.assertEqual(check.get("if"), "needs.changes.outputs.attempt != github.run_attempt")
        self.assertEqual(check.get("run"), "bash .github/scripts/release-gate.sh")

    def test_deploys_never_restore_caches_from_pull_request_checks(self):
        for name, job in self.workflow["jobs"].items():
            for step in job["steps"]:
                uses = step.get("uses", "")
                self.assertFalse(uses.startswith("actions/cache"), name)
                if uses.startswith("actions/setup-node@"):
                    self.assertIs(step["with"].get("package-manager-cache"), False, name)

    def test_a_github_outage_while_recording_never_fails_a_healthy_deploy(self):
        for name in ("Record the production deployment", "Publish deploy commit status"):
            step = next(s for s in self.deploy["steps"] if s.get("name") == name)
            self.assertIs(step.get("continue-on-error"), True, name)

    def test_rollback_restarts_production_only_when_the_deploy_changed_it(self):
        steps = self.jobs["rollback"]["steps"]
        restore = next(s for s in steps if s.get("name", "").startswith("Roll back to the pre-deploy"))
        self.assertEqual(restore.get("if"), "steps.changed.outputs.changed == 'true'")

    def restores(self, outcome: str, serves: str) -> bool:
        """Whether the rollback job restores the snapshot, after `Deploy to production` ended as `outcome`."""
        match = re.fullmatch(r"\$\{\{ (.+) \}\}", self.deploy["outputs"]["snapshot"])
        if match is None:
            self.fail("deploy.outputs.snapshot must be a GitHub Actions expression")
        expression = match[1]
        values = {"steps.deploy.outcome": outcome, "steps.snapshot_artifact.outputs.name": "production-rollback-snapshot-1"}
        python = re.sub(r"steps\.[\w.]+", lambda m: repr(values[m[0]]), expression).replace("&&", "and").replace("||", "or")
        name = cast(object, eval(python, {"__builtins__": {}}))  # noqa: S307
        steps = {s.get("id"): s for s in self.jobs["rollback"]["steps"]}
        self.assertEqual(steps["snapshot"].get("if"), "needs.deploy.outputs.snapshot != ''")
        self.assertEqual(steps["changed"].get("if"), "steps.snapshot.outcome == 'success'")
        if not name:
            return False
        with tempfile.TemporaryDirectory() as directory:
            snapshot = Path(directory, "snapshot/production-rollback-snapshot.json")
            snapshot.parent.mkdir()
            snapshot.write_text(json.dumps({"has_previous": True, "serving_version": "before"}))
            output = Path(directory, "output")
            if "run" not in steps["changed"]:
                self.fail("rollback changed step must have a run command")
            subprocess.run(["bash", "-e", "-c", steps["changed"]["run"]], check=True, env={
                "PATH": os.environ["PATH"], "RUNNER_TEMP": directory, "GITHUB_OUTPUT": str(output),
                "ACTIVE": json.dumps({"versions": [{"version_id": serves, "percentage": 100}]})})
            return output.read_text() == "changed=true\n"

    def test_a_deploy_that_stopped_before_its_upload_leaves_a_manual_change_in_place(self):
        """The rollback job sees only that another version serves. Before the upload, that can't be this run's version."""
        upload = next(s for s in self.deploy["steps"] if s.get("id") == "deploy")
        self.assertNotIn("if", upload, "so it is skipped once an earlier step fails or the job is cancelled")
        self.assertFalse(self.restores("skipped", "by hand"))
        for outcome in ("success", "failure", "cancelled"):
            with self.subTest(outcome):
                self.assertTrue(self.restores(outcome, "this run's upload"))
                self.assertFalse(self.restores(outcome, "before"), "production did not change")


class Previews(unittest.TestCase):
    def test_preview_deploys_only_labeled_same_repository_prs_one_at_a_time(self):
        workflow = load("deploy-preview.yml")
        self.assertEqual(set(workflow["on"]), {"pull_request"})
        self.assertNotIn("concurrency", workflow, "a workflow-level group would queue unlabeled PR events and drop a pending teardown")
        self.assertEqual(workflow["jobs"]["deploy_preview"]["concurrency"],
                         {"group": "two-bot-preview", "cancel-in-progress": False})
        condition = workflow["jobs"]["deploy_preview"]["if"]
        self.assertIn("head.repo.full_name == github.repository", condition)
        self.assertIn("'preview'", condition)

    def test_preview_deploys_a_config_stamped_with_the_checked_out_commit(self):
        steps = load("deploy-preview.yml")["jobs"]["deploy_preview"]["steps"]
        names = [step.get("name", "") for step in steps]
        render = steps[names.index("Render the preview deploy config with the checked-out commit")]
        self.assertIn('sha="$(git rev-parse HEAD)"', render["run"])
        self.assertIn("production_deploy.py preview", render["run"])
        deploy = steps[names.index("Deploy the PR head to staging")]
        self.assertLess(names.index(render["name"]), names.index(deploy["name"]))
        self.assertTrue(deploy["with"]["command"].startswith("deploy --config ${{ runner.temp }}/preview-deploy.json --env staging "))

    def test_cleanup_runs_default_branch_code_only(self):
        workflow = load("deploy-preview-cleanup.yml")
        self.assertEqual(set(workflow["on"]), {"pull_request_target", "workflow_dispatch"})
        for job in workflow["jobs"].values():
            self.assertIn("github.ref == 'refs/heads/main'", job["if"])
            for step in job["steps"]:
                ref = (step.get("with") or {}).get("ref", "")
                self.assertNotIn("pull_request.head", str(ref))


class RemovedGates(unittest.TestCase):
    def test_removed_workflows_stay_removed(self):
        for name in REMOVED:
            self.assertFalse((WORKFLOWS / name).exists(), name)

    def test_release_does_not_wait_for_staging(self):
        self.assertNotIn("deploy-staging", (WORKFLOWS / "release.yml").read_text())

    def test_ci_runs_the_migration_safety_check_inside_check(self):
        ci = load("ci.yml")
        self.assertIn("migration", ci["jobs"]["check"]["needs"])


class WorkerEnvironment(TypedDict, total=False):
    vars: dict[str, object]


class WorkerConfig(WorkerEnvironment):
    env: dict[str, WorkerEnvironment]


class DeployGateScript(unittest.TestCase):

    SHA = "a" * 40
    DEPLOY_ID = "2026.12.11.1+aaaaaaa"

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def call(self, *argv: str) -> tuple[str | int | None, str]:
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            try:
                code = production_deploy.main(list(argv))
            except SystemExit as exc:
                code = exc.code
        return code, output.getvalue()

    def readyz(self, report=None, raw=None, status="200"):
        body = self.root / "readyz.json"
        body.write_bytes(raw if raw is not None else json.dumps(report).encode())
        return self.call("readyz", "--sha", self.SHA, "--mode", "deploy", "--build-id", "900-1",
                         "--status", status, "--body", str(body))

    def live_report(self):
        return {"build_revision": self.SHA, "build_id": "900-1", "components": [["gateway", "ready"]]}

    def test_render_stamps_the_build_identity_and_keeps_capture_off(self):
        out = self.root / "deploy.json"
        code, message = self.call("render", "--config", str(ROOT / "wrangler/wrangler.toml"), "--out", str(out),
                                  "--sha", self.SHA, "--run-id", "900", "--attempt", "1",
                                  "--deploy-id", self.DEPLOY_ID)
        self.assertEqual(code, 0, message)
        config = json.loads(out.read_text())
        production = config["env"]["production"]
        self.assertEqual(production["containers"][0]["image_vars"], {
            "BOT_BUILD_REVISION": self.SHA, "BOT_BUILD_ID": "900-1", "BOT_DEPLOY_ID": self.DEPLOY_ID})
        self.assertEqual(production["vars"]["CONTAINER_RELEASE"], self.SHA)
        self.assertFalse(set(production["vars"]) & set(production_deploy.CAPTURE_FLAGS))
        self.assertTrue(Path(config["main"]).is_absolute())

    def test_no_committed_environment_turns_on_poll_capture(self):
        config = cast(WorkerConfig, tomllib.loads((ROOT / "wrangler/wrangler.toml").read_text()))
        self.assertLessEqual({"staging", "production"}, set(config["env"]))
        self.assertNotIn("TWO_EVENT_STORE_POLLS", config.get("vars", {}))
        for name, environment in config["env"].items():
            with self.subTest(environment=name):
                self.assertNotIn("TWO_EVENT_STORE_POLLS", environment.get("vars", {}))

    def test_production_render_strips_poll_capture(self):
        source, out = self.root / "wrangler.toml", self.root / "deploy.json"
        for value in ("0", "1"):
            with self.subTest(value=value):
                source.write_text(f"""
name = "two-bot-next"
main = "src/index.ts"
[[env.production.containers]]
class_name = "TwoBotContainer"
image = "../Dockerfile"
max_instances = 1
[env.production.vars]
TWO_RETENTION_MODE = "execute"
TWO_EVENT_STORE_POLLS = "{value}"
""")
                code, message = self.call("render", "--config", str(source), "--out", str(out),
                                          "--sha", self.SHA, "--run-id", "900", "--attempt", "1",
                                          "--deploy-id", self.DEPLOY_ID)
                self.assertEqual(code, 0, message)
                self.assertEqual(json.loads(out.read_text())["env"]["production"]["vars"],
                                 {"TWO_RETENTION_MODE": "execute", "CONTAINER_RELEASE": self.SHA})

    def test_preview_stamps_only_the_staging_build_and_refuses_a_malformed_sha(self):
        out = self.root / "preview.json"
        code, message = self.call("preview", "--config", str(ROOT / "wrangler/wrangler.toml"), "--out", str(out),
                                  "--sha", self.SHA, "--run-id", "900", "--attempt", "2")
        self.assertEqual(code, 0, message)
        config = json.loads(out.read_text())
        self.assertEqual(config["env"]["staging"]["containers"][0]["image_vars"],
                         {"BOT_BUILD_REVISION": self.SHA, "BOT_BUILD_ID": "900-2"})
        self.assertNotIn("image_vars", config["env"]["production"]["containers"][0])
        self.assertTrue(Path(config["env"]["staging"]["containers"][0]["image"]).is_absolute())
        out.unlink()
        for sha in ("unknown", self.SHA[:7], self.SHA.upper(), self.SHA + "a"):
            code, _ = self.call("preview", "--config", str(ROOT / "wrangler/wrangler.toml"), "--out", str(out),
                                "--sha", sha, "--run-id", "900", "--attempt", "2")
            self.assertNotEqual(code, 0, sha)
            self.assertFalse(out.exists(), sha)

    def test_render_refuses_a_deploy_id_for_another_commit(self):
        code, _ = self.call("render", "--config", str(ROOT / "wrangler/wrangler.toml"),
                            "--out", str(self.root / "deploy.json"), "--sha", "b" * 40,
                            "--run-id", "900", "--attempt", "1", "--deploy-id", self.DEPLOY_ID)
        self.assertNotEqual(code, 0)
        self.assertFalse((self.root / "deploy.json").exists())

    def test_readyz_passes_this_build_with_the_gateway_ready(self):
        code, message = self.readyz(self.live_report())
        self.assertEqual(code, 0, message)

    def test_readyz_refuses_over_the_body_cap_before_parsing(self):
        code, message = self.readyz(raw=b'{"build_revision": "' + self.SHA.encode() + b'"}' + b"#" * (64 * 1024))
        self.assertNotEqual(code, 0, message)
        self.assertIn("body cap", message)

    def test_readyz_refuses_unparsable_mismatched_or_unready_answers(self):
        code, message = self.readyz(raw=b"not json")
        self.assertNotEqual(code, 0, message)
        for report in (dict(self.live_report(), build_revision="f" * 40),
                       dict(self.live_report(), build_id="899-1"),
                       dict(self.live_report(), components=[["gateway", "down"]]),
                       {"build_revision": self.SHA}):
            with self.subTest(report=report):
                code, message = self.readyz(report)
                self.assertNotEqual(code, 0, message)


FAKE_RUNNER = """#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
with open(os.environ["FAKE_RUNNER_LOG"], "a") as log:
    log.write(json.dumps(args) + "\\n")
value = lambda flag: args[args.index(flag) + 1]
pending = [int(v) for v in os.environ["FAKE_PENDING"].split(",") if v]
print(json.dumps({
    "target": {"host": value("--production-host"), "database": value("--production-database"),
               "branch_id": value("--production-branch-id")},
    "pending_before": pending, "pending_store_before": [],
    "plan_manifest_sha256": "a" * 64, "store_plan_manifest_sha256": "b" * 64,
}))
"""
GATE_WITHHELD = "HTTP/2 503\r\ncache-control: private, no-store\r\nx-leaderboard-gate: withheld\r\n"
GATE_PASSED = "HTTP/2 302\r\ncache-control: no-store, private\r\nx-leaderboard-gate: passed\r\n"
GATE_WAITING = GATE_PASSED.replace("passed", "waiting")
FAKE_WEBSITE = """#!/bin/sh
for url; do :; done
echo "$url" >> "$FAKE_WEBSITE_LOG"
case "$url" in
  ${FAKE_BYPASS:-none}) printf 'HTTP/2 200\\r\\n' ;;
  *) [ -n "$FAKE_WEBSITE" ] || exit 7; printf '%s' "$FAKE_WEBSITE" ;;
esac
"""
PLAN_VARS = {"vars.TWO_BOT_PRODUCTION_HOST": "db.example.test", "vars.TWO_BOT_PRODUCTION_DATABASE": "synthetic",
             "vars.TWO_BOT_PRODUCTION_BRANCH_ID": "branch01"}
EXPRESSION = re.compile(r"\$\{\{\s*([A-Za-z0-9_.]+)\s*\}\}")


class MigrationStepsRun(unittest.TestCase):
    """Runs the migrate_plan and migrate_apply step scripts with a stand-in runner.

    Expressions resolve per job as GitHub resolves them: an absent secret, var or
    job output is the empty string, and the apply environment holds no vars.
    """

    def setUp(self):
        self.jobs = load("deploy-production.yml")["jobs"]
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        tools = self.tmp / "tools"
        tools.mkdir()
        (tools / "apt-get").write_text("#!/bin/sh\nexit 0\n")
        (tools / "apt-get").chmod(0o755)
        for name, body in (("curl", FAKE_WEBSITE), ("sleep", "#!/bin/sh\n")):
            (tools / name).write_text(body)
            (tools / name).chmod(0o755)
        self.env = {"PATH": f"{tools}:{os.environ['PATH']}", "GITHUB_SHA": "c" * 40, "GITHUB_RUN_ID": "1",
                    "FAKE_RUNNER_LOG": str(self.tmp / "calls.jsonl"), "FAKE_PENDING": "509,510",
                    "FAKE_WEBSITE": GATE_WITHHELD, "FAKE_WEBSITE_LOG": str(self.tmp / "website.log")}

    def run_step(self, job, name, cwd, settings):
        step = next(s for s in self.jobs[job]["steps"] if s.get("name") == name)
        self.assertEqual(step["shell"], "bash")
        output = cwd / "github_output"
        output.write_text("")
        env = dict(self.env, GITHUB_OUTPUT=str(output))
        for key, value in step.get("env", {}).items():
            env[key] = EXPRESSION.sub(lambda m: settings.get(m.group(1), ""), str(value))
        script = cwd / "step.sh"
        script.write_text(step["run"])
        done = subprocess.run(["bash", "--noprofile", "--norc", "-eo", "pipefail", str(script)],
                              cwd=cwd, env=env, capture_output=True, text=True)
        outputs = dict(line.split("=", 1) for line in output.read_text().splitlines())
        return done.returncode, outputs

    def plan(self) -> tuple[Path, dict[str, str]]:
        work = self.tmp / "plan"
        (work / "target/debug").mkdir(parents=True)
        runner = work / "target/debug/staging-migrate"
        runner.write_text(FAKE_RUNNER)
        runner.chmod(0o755)
        code, outputs = self.run_step("migrate_plan", "Plan (read-only)", work, PLAN_VARS)
        self.assertEqual(code, 0)
        return work, outputs

    def apply(self, plan_work: Path, outputs: dict[str, str], change: Callable[[Path], None] | None = None) -> int:
        work = self.tmp / "apply"
        (work / "plan/target/debug").mkdir(parents=True)
        shutil.copyfile(plan_work / "production-migrate-manifest.json", work / "plan/production-migrate-manifest.json")
        shutil.copyfile(plan_work / "target/debug/staging-migrate", work / "plan/target/debug/staging-migrate")
        (work / "scripts").mkdir()
        shutil.copy(ROOT / "scripts/require-web-leaderboard-gate.sh", work / "scripts")
        if change:
            change(work / "plan")
        settings = {"secrets.TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL": "postgres://synthetic"}
        settings |= {f"needs.migrate_plan.outputs.{k}": v for k, v in outputs.items()}
        code, _ = self.run_step("migrate_apply", "Apply the planned migrations", work, settings)
        return code

    def calls(self):
        log = Path(self.env["FAKE_RUNNER_LOG"])
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def destination(self, call):
        return [call[call.index(flag) + 1] for flag in
                ("--production-host", "--production-database", "--production-branch-id")]

    def test_apply_migrates_the_destination_its_plan_verified(self):
        work, outputs = self.plan()
        self.assertEqual(outputs["pending"], "true")
        self.assertEqual(self.apply(work, outputs), 0)
        plan_call, apply_call = self.calls()
        self.assertIn("--apply", apply_call)
        self.assertEqual(self.destination(apply_call), ["db.example.test", "synthetic", "branch01"])
        self.assertEqual(self.destination(apply_call), self.destination(plan_call))

    def test_apply_refuses_a_changed_plan_or_runner_before_running_it(self):
        def retarget(plan: Path) -> None:
            manifest = plan / "production-migrate-manifest.json"
            document = json.loads(manifest.read_text())
            document["target"]["host"] = "db.elsewhere.test"
            manifest.write_text(json.dumps(document))

        def swap_runner(plan: Path) -> None:
            with (plan / "target/debug/staging-migrate").open("a") as runner:
                runner.write("# changed\n")

        for change in (retarget, swap_runner):
            with self.subTest(change.__name__):
                Path(self.env["FAKE_RUNNER_LOG"]).unlink(missing_ok=True)
                shutil.rmtree(self.tmp / "plan", ignore_errors=True)
                shutil.rmtree(self.tmp / "apply", ignore_errors=True)
                work, outputs = self.plan()
                self.assertNotEqual(self.apply(work, outputs, change), 0)
                self.assertEqual(len(self.calls()), 1, "apply must not start the runner")

    def test_apply_refuses_without_the_plan_jobs_digest(self):
        work, outputs = self.plan()
        outputs.pop("plan_sha256")
        self.assertNotEqual(self.apply(work, outputs), 0)
        self.assertEqual(len(self.calls()), 1, "apply must not start the runner")

    def test_leaderboard_hides_wait_for_the_websites_gate(self):
        site = "https://togetherweown.com"
        cases = {
            "withheld by the gate": (GATE_WITHHELD, "", True),
            "passed by the gate": (GATE_PASSED, "", True),
            "a gate that waits for 0511": (GATE_WAITING, "", True),
            "a waiting answer a cache may keep": (GATE_WAITING.replace("no-store", "max-age=60"), "", False),
            "no gate": ("HTTP/2 200\r\ncache-control: private, no-store\r\n", "", False),
            "website down": ("", "", False),
            "a cached answer": (GATE_PASSED + "age: 30\r\n", "", False),
            "a withheld answer that is not a 503": (GATE_WITHHELD.replace("503", "200"), "", False),
            "a withheld answer a cache may keep": (GATE_WITHHELD.replace("private, no-store", "public"), "", False),
            "data requests go around the gate": (GATE_PASSED, f"{site}/leaderboards/members/__data.json", False),
            "encoded addresses go around the gate": (GATE_PASSED, f"{site}/leaderboards/%6Dembers", False),
        }
        for name, (website, bypass, applies) in cases.items():
            with self.subTest(name):
                Path(self.env["FAKE_RUNNER_LOG"]).unlink(missing_ok=True)
                shutil.rmtree(self.tmp / "plan", ignore_errors=True)
                shutil.rmtree(self.tmp / "apply", ignore_errors=True)
                self.env |= {"FAKE_PENDING": "510,511", "FAKE_WEBSITE": website, "FAKE_BYPASS": bypass}
                work, outputs = self.plan()
                self.assertEqual(self.apply(work, outputs) == 0, applies)
                self.assertEqual(len(self.calls()), 2 if applies else 1)

    def test_other_migrations_do_not_wait_for_the_website(self):
        self.env |= {"FAKE_PENDING": "512", "FAKE_WEBSITE": ""}
        work, outputs = self.plan()
        self.assertEqual(self.apply(work, outputs), 0)
        self.assertFalse(Path(self.env["FAKE_WEBSITE_LOG"]).exists())

    def test_nothing_pending_skips_apply(self):
        self.env["FAKE_PENDING"] = ""
        _, outputs = self.plan()
        self.assertEqual(outputs["pending"], "false")
        self.assertIn("pending == 'true'", self.jobs["migrate_apply"]["if"])


if __name__ == "__main__":
    unittest.main()
