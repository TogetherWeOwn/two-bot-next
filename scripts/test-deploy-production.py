#!/usr/bin/env python3
"""Offline policy fixtures for the automatic production deploy and PR previews.

Every merge to main deploys production with no manual gate; staging is replaced
by label-triggered PR previews. These tests pin that shape so a later edit
cannot quietly bring back a gate or a second trigger.
"""

import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[1]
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
        text = yaml.safe_dump(self.workflow)  # parsed, so comments cannot trip it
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


if __name__ == "__main__":
    unittest.main()
