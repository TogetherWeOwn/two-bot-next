#!/usr/bin/env python3

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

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


class DeployProduction(unittest.TestCase):
    def setUp(self):
        self.workflow = load("deploy-production.yml")
        self.deploy = self.workflow["jobs"]["deploy"]

    def test_runs_on_push_to_main_and_manual_redeploy_only(self):
        triggers = self.workflow["on"]
        self.assertEqual(set(triggers), {"push", "workflow_dispatch"})
        self.assertEqual(triggers["push"], {"branches": ["main"]})
        self.assertFalse((triggers["workflow_dispatch"] or {}).get("inputs"), "no SHA or rollback inputs")

    def test_serializes_without_cancelling_a_running_deploy(self):
        self.assertEqual(self.workflow["concurrency"],
                         {"group": "two-bot-production", "cancel-in-progress": False})

    def test_deploy_job_is_main_only_with_one_branch_policy_environment(self):
        self.assertIn("github.ref == 'refs/heads/main'", self.deploy["if"])
        self.assertEqual(self.deploy["environment"], {"name": "production"})
        self.assertEqual(self.deploy["timeout-minutes"], 15)
        self.assertEqual(self.deploy["runs-on"], "ubuntu-latest")

    def test_posts_the_deploy_status_last(self):
        step = self.deploy["steps"][-1]
        self.assertIn("deploy / production", step["with"]["script"])
        self.assertEqual(step["if"], "always()")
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
        self.assertIn("run_attempt", upload["with"]["name"], "a rerun must not read an earlier attempt's snapshot")
        download = next(s for s in jobs["rollback"]["steps"] if "download-artifact" in s.get("uses", ""))
        self.assertEqual(download["with"]["name"], "${{ needs.deploy.outputs.snapshot }}")
        self.assertIn("outputs.snapshot != ''", download["if"], "an empty name downloads every artifact")

    def test_migrations_apply_before_the_deploy_job(self):
        jobs = self.workflow["jobs"]
        self.assertIn("migrate_apply", jobs["deploy"]["needs"])
        self.assertEqual(jobs["migrate_apply"]["needs"], "migrate_plan")
        self.assertEqual(jobs["migrate_plan"]["environment"], {"name": "production-migrate-plan"})
        self.assertEqual(jobs["migrate_apply"]["environment"], {"name": "production-migrate-apply"})

    def test_a_rerun_of_an_older_push_refuses_before_anything_runs(self):
        first = self.deploy["steps"][0]
        self.assertEqual(first.get("if"), "github.run_attempt != '1'")
        self.assertIn('if [ "$head" != "$SHA" ]', first["run"])
        self.assertIn("exit 1", first["run"])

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


if __name__ == "__main__":
    unittest.main()
