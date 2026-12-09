"""Synthetic protected staging recovery evidence."""

from contextlib import redirect_stderr
from io import BytesIO, StringIO
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, call, patch
from urllib.error import HTTPError

from test_staging_recovery_status import (
    ACCOUNT, APP, DEPLOYMENTS, ENV, FINGERPRINT, IMAGE, ROLLOUT, SOURCE, VERSION, VERSION_DETAIL,
)
from test_staging_recovery_status import plan_fixture, provider_fixture
import staging_bootstrap as bootstrap
import staging_recovery_status as status
import staging_rollout as rollout
from staging_recovery_status import projection_hash, store_projection_hash

class Response(BytesIO):
    status = 200
    headers = {}

def recovery_plan_fixture():
    plan = plan_fixture()
    source = {"version": 475, "description": "attendance recovery boundary", "sha384": "4" * 96}
    plan["source_migrations"].insert(0, source)
    for key in ("ledger_before", "ledger_after"):
        plan[key].insert(0, dict(source, success=True))
    plan["plan_manifest_sha256"] = projection_hash(plan)
    plan["store_plan_manifest_sha256"] = store_projection_hash(plan)
    return plan

def reviewed_plan_output(root, plan, source):
    (root / "staging-schema-gate-manifest.json").write_text(json.dumps(plan))
    event, output = root / "event.json", root / "output"
    event.write_text(json.dumps({"inputs": {"recovery_mode": "verified"}}))
    env = {"GITHUB_EVENT_PATH": str(event), "GITHUB_OUTPUT": str(output), "GITHUB_SHA": "f" * 40,
           "RECOVERY_PLAN_SOURCE": source, "REVIEWED_PLAN": "fixture", "PYTHONDONTWRITEBYTECODE": "1"}
    subprocess.run([sys.executable, bootstrap.__file__, "plan"], cwd=root, env=env,
                   capture_output=True, text=True, timeout=5, check=True)
    return dict(line.split("=", 1) for line in output.read_text().splitlines())

class StagingBootstrapTests(unittest.TestCase):
    def setUp(self):
        self.routes = provider_fixture()
        self.state = {"deploymentId": VERSION, "running": False, "runtimeDatabaseFingerprint": FINGERPRINT,
                      "runtimeDatabaseStartupGuard": True, "owner": {"phase": "active", "deploymentId": VERSION}}

    def test_verifier_refuses_unproved_or_different_effective_binding(self):
        deferred = [bootstrap.GateError("ownership_deployment_mismatch"), {**self.state, "deploymentId": "b" * 8 + VERSION[8:]}, self.state]
        with patch.object(bootstrap, "read_ownership", side_effect=deferred) as read:
            self.assertEqual(bootstrap.read_after_update(read, VERSION, FINGERPRINT, lambda _: None), self.state)
        for update in ({"runtimeDatabaseFingerprint": None}, {"runtimeDatabaseFingerprint": "f" * 64},
                       {"runtimeDatabaseStartupGuard": None}, {"running": True}, {"deploymentId": "stale"}):
            with self.subTest(update=update), self.assertRaises(bootstrap.GateError):
                bootstrap.attest(self, lambda _: {**self.state, **update}, VERSION, SOURCE, FINGERPRINT)

        def split_traffic(_):
            self.routes[DEPLOYMENTS]["deployments"][0]["versions"][0]["percentage"] = 50
            return self.state

        with self.assertRaisesRegex(bootstrap.GateError, "recovery_serving_version_mismatch"):
            bootstrap.attest(self, split_traffic, VERSION, SOURCE, FINGERPRINT)

    def api(self, path):
        return self.routes[path]

    def forward_fixture(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="staging-attestation-fixture-")))
        (root / "receipt.json").write_text(json.dumps({"worker_version": VERSION}))
        env = {**ENV, "DEPLOY_SHA": SOURCE, "RECOVERY_MODE": "verified", "RECOVERY_FINGERPRINT": FINGERPRINT,
               "ROLLOUT_DIR": str(root)}
        evidence = root / "staging-runtime-binding.json"
        return env, evidence

    def test_reviewed_forward_verify_accepts_bootstrap_and_verified_modes_only(self):
        env, evidence = self.forward_fixture()
        env.update(GITHUB_SHA="f" * 40, REVIEWED_SOURCE=SOURCE)
        with patch.object(bootstrap, "Client", return_value=self), patch.object(bootstrap, "read_ownership", return_value=self.state):
            self.assertEqual(bootstrap.main(["verify"], env), 0)
        self.assertEqual(json.loads(evidence.read_text())["source_sha"], SOURCE)
        with patch.object(bootstrap, "Client", return_value=self), patch.object(bootstrap, "read_ownership", return_value=self.state):
            self.assertEqual(bootstrap.main(["verify"], dict(env, RECOVERY_MODE="bootstrap")), 0)
        self.assertEqual(json.loads(evidence.read_text())["source_sha"], SOURCE)
        with patch.object(bootstrap, "Client") as client, redirect_stderr(StringIO()):
            self.assertEqual(bootstrap.main(["verify"], dict(env, RECOVERY_MODE="standard")), 1)
        client.assert_not_called()

if __name__ == "__main__":
    unittest.main()
