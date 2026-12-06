"""Source and execution regressions for the ordinary workflow hardening."""

import hashlib
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import unittest

import yaml

from runner_policy import expected_runner

ROOT = Path(__file__).resolve().parents[2]


def workflow(name):
    return yaml.load((ROOT / ".github/workflows" / name).read_text(), Loader=yaml.BaseLoader)


class WorkflowHardeningTests(unittest.TestCase):
    def test_setup_python_uses_github_distribution_with_reviewed_versions(self):
        pin = "actions/setup-python@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0"
        callers = (
            ("mutation.yml", "python-mutation", "3.12.16", "steps.plan.outputs.python_fixture == 'true'"),
        )
        for filename, job_id, version, condition in callers:
            with self.subTest(workflow=filename):
                job = workflow(filename)["jobs"][job_id]
                # Boat runs the same Ubuntu 24.04 x64 image family as ubuntu-latest.
                self.assertEqual(job["runs-on"], expected_runner(filename, job_id))
                steps = [step for step in job["steps"]
                         if step.get("uses", "").startswith("actions/setup-python@")]
                self.assertEqual(len(steps), 1)
                self.assertEqual(steps[0]["uses"], pin)
                self.assertEqual(steps[0]["with"], {"python-version": version})
                self.assertEqual(steps[0].get("if"), condition)

    def test_selectors_treat_event_as_data_and_keep_fail_closed_defaults(self):
        jobs = workflow("check.yml")["jobs"]
        for job_id in ("job-inputs", "container-inputs"):
            step = next(s for s in jobs[job_id]["steps"] if s.get("id") == "select")
            self.assertEqual(step["env"]["EVENT_NAME"], "${{ github.event_name }}")
            if job_id == "job-inputs":
                self.assertEqual(step["env"]["PR_DRAFT"], "${{ github.event.pull_request.draft }}")
            self.assertNotIn("${{", step["run"])
            # A ready candidate can narrow its plan only after the trusted
            # selector returns a valid Markdown result.
            for event, succeeds, selected, full in (("pull_request", True, False, "false"),
                                                    ("pull_request", False, True, "false"),
                                                    ("pull_request", None, True, "false"),
                                                    ("pull_request", True, False, "true"),
                                                    ("pull_request", None, True, "true"),
                                                    ("pull_request", True, True, ""),
                                                    ("workflow_dispatch", True, True, "true"),
                                                    ("$(printf not-a-command)", True, True, "false")):
                if job_id == "container-inputs" and full != "false":
                    continue  # The independent container selector ignores the mode.
                with self.subTest(job=job_id, event=event, succeeds=succeeds, full=full):
                    with tempfile.TemporaryDirectory() as tmp:
                        output = Path(tmp) / "output"
                        result = ("rust=false\\nworker=false\\nparity=false\\nsupply=false\\n"
                                  "docs=true\\nvoice=false\\ndb-compat=false\\nmigrations=false\\n"
                                  "workflow-fixtures=false\\nnextest=false\\nworker-drift-only=false\\n"
                                  "fuzz=false\\n"
                                  if job_id == "job-inputs" else "false\\n")
                        if succeeds is None and job_id == "job-inputs":
                            # The current base schema has fuzz but no Worker drift evidence.
                            result = result.replace("worker-drift-only=false\\n", "")
                        if succeeds is None and job_id == "container-inputs":
                            continue  # The independent container selector is unchanged here.
                        shim = ("git() { test \"$*\" = 'show " + "a" * 40
                                + ":scripts/job-inputs.py'; }\n"
                                "python3() { printf '%b' '" + result + "'; return "
                                + ("1" if succeeds is False else "0") + "; }\n")
                        proc = subprocess.run(
                            ["bash", "-e", "-o", "pipefail", "-c", shim + step["run"]],
                            env={"PATH": os.defpath, "EVENT_NAME": event, "FULL_SUITE": full,
                                 "PR_DRAFT": "false" if event == "pull_request" else "",
                                 "REUSE": "false", "BASE_SHA": "a" * 40,
                                 "HEAD_SHA": "b" * 40, "MERGE_SHA": "c" * 40,
                                 "RUNNER_TEMP": tmp, "GITHUB_WORKSPACE": tmp, "GITHUB_OUTPUT": str(output)},
                            capture_output=True, text=True, timeout=5,
                        )
                        self.assertEqual(proc.returncode, 0, proc.stderr)
                        values = dict(line.split("=", 1) for line in output.read_text().splitlines())
                        for key in (("rust", "worker", "parity", "supply", "voice", "migrations", "workflow-fixtures")
                                    if job_id == "job-inputs" else ("build",)):
                            self.assertEqual(values[key], str(selected).lower())
                        if job_id == "job-inputs":
                            self.assertEqual(values["fuzz"], "true")
                            self.assertEqual(values["docs"], str(not selected).lower())
                            self.assertEqual(values["db-compat"],
                                             str(selected and event == "pull_request").lower())
                            self.assertEqual(values["worker-drift-only"], "false")
                            self.assertEqual(values["full-suite"], full if selected else "false")
                        self.assertIn("(event=" + event + ")", proc.stdout)

    def test_job_inputs_reuse_selects_no_lane_only_on_a_main_push(self):
        step = next(s for s in workflow("check.yml")["jobs"]["job-inputs"]["steps"] if s.get("id") == "select")
        lanes = ("rust", "worker", "parity", "supply", "docs", "voice", "db-compat", "migrations",
                 "workflow-fixtures", "nextest", "worker-drift-only", "fuzz")
        # The selector must never be consulted on a reuse; a shim proves it.
        shim = "git() { exit 97; }\npython3() { exit 98; }\n"
        for event, reuse, attested in (("push", "true", True), ("push", "false", False),
                                       ("pull_request", "true", False), ("schedule", "true", False)):
            with self.subTest(event=event, reuse=reuse), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "output"
                proc = subprocess.run(
                    ["bash", "-e", "-o", "pipefail", "-c", shim + step["run"]],
                    env={"PATH": os.defpath, "EVENT_NAME": event, "FULL_SUITE": str(not attested).lower(),
                         "REUSE": reuse, "BASE_SHA": "a" * 40, "HEAD_SHA": "b" * 40,
                         "MERGE_SHA": "c" * 40, "RUNNER_TEMP": tmp, "GITHUB_WORKSPACE": tmp,
                         "GITHUB_OUTPUT": str(output)},
                    capture_output=True, text=True, timeout=5)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                values = dict(line.split("=", 1) for line in output.read_text().splitlines())
                self.assertEqual(values.pop("full-suite"), str(not attested).lower())
                self.assertEqual(tuple(values), lanes)
                self.assertEqual(values["worker-drift-only"], "false")
                if attested:
                    self.assertEqual(set(values.values()), {"false"})
                else:
                    self.assertEqual(values["rust"], "true")
                    self.assertEqual(values["supply"], "true")
                    self.assertEqual(values["fuzz"], "true")

    def test_new_explicit_names_preserve_the_previous_jobs_api_identity(self):
        for name, ids in {
            "nightly.yml": ("changes",),
            "pipeline-benchmark.yml": ("benchmark",),
            "release.yml": ("sbom-target", "verify-sbom", "attach-sbom"),
        }.items():
            for job_id in ids:
                with self.subTest(workflow=name, job=job_id):
                    self.assertEqual(workflow(name)["jobs"][job_id]["name"], job_id)

    def test_reported_permission_scopes_keep_their_grants_and_explanations(self):
        scopes = {
            "check.yml": {"job-inputs": {"actions": "read", "pull-requests": "read"}},
            "deploy-staging.yml": {"certify-promotion": {"actions": "read"}},
            "production-migrate.yml": {"apply": {"actions": "read"}},
            "staging-migrate.yml": {"apply": {"actions": "read"}},
            "release.yml": {"attach-sbom": {"contents": "write"}},
            "synthetic-user-flow.yml": {"staging": {"actions": "read"},
                                        "prod-passive": {"actions": "read"}},
        }
        for name, jobs in scopes.items():
            doc = workflow(name)
            text = (ROOT / ".github/workflows" / name).read_text()
            for job_id, grants in jobs.items():
                # Use the parsed grant for semantics; examine the individual
                # source line separately so a YAML comment cannot change it.
                for scope, value in grants.items():
                    with self.subTest(workflow=name, job=job_id, scope=scope):
                        self.assertEqual(doc["jobs"][job_id]["permissions"][scope], value)
                        self.assertRegex(text.split("  " + job_id + ":\n", 1)[1],
                                         rf"(?m)^      {scope}: {value} # \S.+$")


if __name__ == "__main__":
    unittest.main()
