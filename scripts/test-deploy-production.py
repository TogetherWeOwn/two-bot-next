#!/usr/bin/env python3

import contextlib
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import production_deploy  # noqa: E402
import release_candidate  # noqa: E402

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


class DeployProduction(unittest.TestCase):
    def setUp(self):
        self.workflow = load("deploy-production.yml")
        self.deploy = self.workflow["jobs"]["deploy"]

    def test_runs_only_for_a_named_and_approved_candidate(self):
        triggers = self.workflow["on"]
        self.assertEqual(set(triggers), {"workflow_dispatch"})
        inputs = triggers["workflow_dispatch"]["inputs"]
        self.assertEqual(set(inputs), {"candidate_run", "manifest_sha256", "approval"}, "no SHA or rollback inputs")
        self.assertTrue(all(value["required"] for value in inputs.values()))

    def test_serializes_without_cancelling_a_running_deploy(self):
        self.assertEqual(self.workflow["concurrency"],
                         {"group": "two-bot-production", "cancel-in-progress": False, "queue": "max"})

    def test_deploy_job_is_main_only_with_one_branch_policy_environment(self):
        self.assertIn("github.ref == 'refs/heads/main'", self.deploy["if"])
        self.assertEqual(self.deploy["environment"], {"name": "production-release"})
        self.assertEqual(self.deploy["timeout-minutes"], 15)
        self.assertEqual(self.deploy["runs-on"], "ubuntu-latest")

    def test_posts_the_deploy_status_last(self):
        step = self.deploy["steps"][-1]
        self.assertIn("deploy / production", step["with"]["script"])
        self.assertEqual(step["if"], "always() && github.run_attempt == '1'")
        self.assertEqual(self.deploy["permissions"]["statuses"], "write")

    def test_rollback_runs_in_its_own_job_so_a_timeout_cannot_skip_it(self):
        jobs = self.workflow["jobs"]
        self.assertEqual(jobs["rollback"]["needs"], ["gate", "deploy"])
        self.assertNotIn("Roll back", " ".join(step.get("name", "") for step in self.deploy["steps"]))
        self.assertIn("cancelled", jobs["rollback"]["if"])
        upload = next(s for s in self.deploy["steps"] if "upload-artifact" in s.get("uses", ""))
        download = next(s for s in jobs["rollback"]["steps"] if "download-artifact" in s.get("uses", ""))
        self.assertEqual(download["with"]["name"], upload["with"]["name"])
        self.assertIs(download["continue-on-error"], True, "the next step decides whether a missing snapshot is an error")

    def test_migrations_apply_before_the_deploy_job(self):
        jobs = self.workflow["jobs"]
        self.assertIn("migrate_apply", jobs["deploy"]["needs"])
        self.assertEqual(jobs["migrate_apply"]["needs"], "gate")
        plan = load("release-prepare.yml")["jobs"]["migrations"]
        self.assertEqual(plan["environment"], {"name": "production-migrate-plan"})
        self.assertEqual(jobs["migrate_apply"]["environment"], {"name": "production-migrate-apply-release"})

    def test_deploys_never_restore_caches_from_pull_request_checks(self):
        jobs = {**self.workflow["jobs"], **load("release-prepare.yml")["jobs"], **load("release-gate.yml")["jobs"]}
        for name, job in jobs.items():
            for step in job.get("steps", []):
                uses = step.get("uses", "")
                self.assertFalse(uses.startswith("actions/cache"), name)
                if uses.startswith("actions/setup-node@"):
                    self.assertIs(step["with"].get("package-manager-cache"), False, name)

    def test_a_github_outage_while_recording_never_fails_a_healthy_deploy(self):
        for name in ("Record the production deployment", "Publish deploy commit status"):
            step = next(s for s in self.deploy["steps"] if s.get("name") == name)
            self.assertIs(step.get("continue-on-error"), True, name)

    def test_rollback_restarts_production_only_when_the_deploy_changed_it(self):
        steps = self.workflow["jobs"]["rollback"]["steps"]
        restore = next(s for s in steps if s.get("name", "").startswith("Roll back to the pre-deploy"))
        self.assertEqual(restore["if"], "steps.changed.outputs.changed == 'true'")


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


class DeployGateScript(unittest.TestCase):

    SHA = "a" * 40
    DEPLOY_ID = "2026.12.11.1+aaaaaaa"

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def call(self, *argv):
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

    def test_render_ships_the_approved_image_without_building_another(self):
        out = self.root / "deploy.json"
        code, message = self.call("render", "--config", str(ROOT / "wrangler/wrangler.toml"), "--out", str(out),
                                  "--sha", self.SHA, "--run-id", "900", "--attempt", "1",
                                  "--deploy-id", self.DEPLOY_ID, "--image-context", str(self.root / "image"))
        self.assertEqual(code, 0, message)
        container = json.loads(out.read_text())["env"]["production"]["containers"][0]
        self.assertEqual(container["image"], str(self.root.resolve() / "image/Dockerfile"))
        self.assertEqual(container["image_build_context"], str(self.root.resolve() / "image"))
        self.assertNotIn("image_vars", container)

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


LIVE_SHA, LIVE_VERSION = "b" * 40, "00000000-2222-4333-8444-555555555555"
FAKE_RUNNER = """#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
applied = "--apply" in args and not os.environ.get("FAKE_APPLIES_NOTHING")
with open(os.environ["FAKE_RUNNER_LOG"], "a") as log:
    log.write(json.dumps(args) + "\\n")
value = lambda flag: args[args.index(flag) + 1]
pending = [int(v) for v in os.environ["FAKE_PENDING"].split(",") if v]
print(json.dumps({
    "target": {"host": value("--production-host"), "database": value("--production-database"),
               "branch_id": value("--production-branch-id")},
    "pending_before": pending, "pending_store_before": [],
    "ledger_before": [{"version": 1, "success": True}], "ledger_store_before": [], "ledger_store_after": [],
    "ledger_after": [{"version": v, "success": True} for v in [1, *(pending if applied else [])]],
    "plan_manifest_sha256": "a" * 64, "store_plan_manifest_sha256": "b" * 64,
}))
"""
PLAN_VARS = {"vars.TWO_BOT_PRODUCTION_HOST": "db.example.test", "vars.TWO_BOT_PRODUCTION_DATABASE": "synthetic",
             "vars.TWO_BOT_PRODUCTION_BRANCH_ID": "branch01"}
EXPRESSION = re.compile(r"\$\{\{\s*([A-Za-z0-9_.]+)\s*\}\}")


class MigrationStepsRun(unittest.TestCase):
    """Runs the prepared plan and the gated apply step scripts with a stand-in runner.

    Expressions resolve per job as GitHub resolves them: an absent secret, var or
    job output is the empty string, and the apply environment holds no vars.
    """

    def setUp(self):
        self.jobs = {**load("deploy-production.yml")["jobs"], **load("release-prepare.yml")["jobs"]}
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        tools = self.tmp / "tools"
        tools.mkdir()
        (tools / "apt-get").write_text("#!/bin/sh\nexit 0\n")
        (tools / "apt-get").chmod(0o755)
        # Production answers as the approved version, so every refusal below has its own reason.
        (tools / "curl").write_text(f"""#!/bin/sh
printf 'HTTP/2 200\\r\\nx-two-worker-version: {LIVE_VERSION}\\r\\n\\r\\n' > readyz.headers
echo '{{"build_revision": "{LIVE_SHA}"}}' > readyz.json
""")
        (tools / "curl").chmod(0o755)
        self.env = {"PATH": f"{tools}:{os.environ['PATH']}", "GITHUB_SHA": "d" * 40, "GITHUB_RUN_ID": "1",
                    "FAKE_RUNNER_LOG": str(self.tmp / "calls.jsonl"), "FAKE_PENDING": "509,510"}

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

    def plan(self):
        work = self.tmp / "plan"
        (work / "target/debug").mkdir(parents=True)
        runner = work / "target/debug/staging-migrate"
        runner.write_text(FAKE_RUNNER)
        runner.chmod(0o755)
        code, _ = self.run_step("migrations", "Plan (read-only)", work, PLAN_VARS | {"needs.resolve.outputs.source_sha": "c" * 40})
        self.assertEqual(code, 0)
        files = {name: hashlib.sha256((work / "part" / name).read_bytes()).hexdigest()
                 for name in release_candidate.SCOPE_FILES["migrations"]}
        pending = json.loads((work / "part" / release_candidate.PLAN).read_text())["pending_before"]
        return work / "part", release_candidate.gate_outputs(
            {"source_sha": "c" * 40, "expires_at": "2999-01-01T00:00:00Z", "files": files, "components": {"migrations": {
                "baseline": LIVE_SHA, "version": LIVE_VERSION, "pending": pending, "store_pending": []}}})

    def apply(self, part, outputs, change=None):
        work = self.tmp / "apply"
        shutil.copytree(part, work / "release")
        if change:
            change(work / "release/migrations")
        settings = {"secrets.TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL": "postgres://synthetic", "inputs.candidate_run": "900"}
        settings |= {f"needs.gate.outputs.{k}": str(v) for k, v in outputs.items()}
        code, self.reported = self.run_step("migrate_apply", "Apply the planned migrations", work, settings)
        return code

    def calls(self):
        log = Path(self.env["FAKE_RUNNER_LOG"])
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def destination(self, call):
        return [call[call.index(flag) + 1] for flag in
                ("--production-host", "--production-database", "--production-branch-id")]

    def test_apply_migrates_the_destination_its_plan_verified(self):
        work, outputs = self.plan()
        self.assertIs(outputs["migrations_pending"], True)
        self.assertEqual(self.apply(work, outputs), 0)
        plan_call, apply_call = self.calls()
        self.assertIn("--apply", apply_call)
        self.assertEqual(self.destination(apply_call), ["db.example.test", "synthetic", "branch01"])
        self.assertEqual(self.destination(apply_call), self.destination(plan_call))
        for call in (plan_call, apply_call):
            self.assertEqual(call[call.index("--source-sha") + 1], "c" * 40, "the pinned source, not the dispatch commit")
        self.assertEqual(apply_call[apply_call.index("--plan-run-id") + 1], "900")

    def test_apply_reports_what_the_ledger_gained_not_what_was_planned(self):
        part, outputs = self.plan()
        self.assertEqual(self.apply(part, outputs), 0)
        self.assertEqual(json.loads(self.reported["applied"]), {"cutover": [509, 510], "store": []})
        shutil.rmtree(self.tmp / "apply")
        self.env["FAKE_APPLIES_NOTHING"] = "1"
        self.assertEqual(self.apply(part, outputs), 0)
        self.assertEqual(json.loads(self.reported["applied"]), {"cutover": [], "store": []})

    def test_apply_refuses_a_changed_plan_or_runner_before_running_it(self):
        def retarget(plan):
            manifest = plan / "production-migrate-manifest.json"
            document = json.loads(manifest.read_text())
            document["target"]["host"] = "db.elsewhere.test"
            manifest.write_text(json.dumps(document))

        def swap_runner(plan):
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

    def test_apply_refuses_an_approval_that_expired_while_it_waited(self):
        work, outputs = self.plan()
        self.assertNotEqual(self.apply(work, outputs | {"expires": 1}), 0)
        self.assertEqual(len(self.calls()), 1, "only the plan ran")

    def test_apply_refuses_without_the_gates_digest(self):
        work, outputs = self.plan()
        outputs.pop("plan_sha256")
        self.assertNotEqual(self.apply(work, outputs), 0)
        self.assertEqual(len(self.calls()), 1, "apply must not start the runner")

    def test_nothing_pending_skips_apply(self):
        self.env["FAKE_PENDING"] = ""
        _, outputs = self.plan()
        self.assertIs(outputs["migrations_pending"], False)
        self.assertIn("migrations_pending == 'true'", self.jobs["migrate_apply"]["if"])


if __name__ == "__main__":
    unittest.main()
