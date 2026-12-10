"""Disposable provider, ownership and dispatch evidence for the protected inventory."""

from contextlib import redirect_stderr, redirect_stdout
from copy import deepcopy
from hashlib import sha256
from io import BytesIO, StringIO
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, call, patch
from zipfile import ZIP_DEFLATED, ZipFile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import staging_recovery_status as status

SOURCE = "a" * 40
ACCOUNT = "b" * 32
CLOUDFLARE = {"CLOUDFLARE_ACCOUNT_ID": ACCOUNT, "CLOUDFLARE_API_TOKEN": "provider-fixture"}
CONTROL = {"STAGING_WORKER_URL": status.ORIGIN, "OWNERSHIP_CONTROL_TOKEN": "synthetic-ownership-token-of-valid-length"}
ENV = {**CLOUDFLARE, **CONTROL, "GITHUB_SHA": SOURCE, "GITHUB_RUN_ID": "19"}
WORKFLOW_SHA = "c" * 40
MAIN_TIP = "e" * 40
DISPATCH = {**ENV, "GITHUB_REPOSITORY": status.REPO, "GITHUB_REPOSITORY_ID": "1396224242",
            "GITHUB_EVENT_NAME": "workflow_dispatch", "GITHUB_RUN_ATTEMPT": "1",
            "GITHUB_REF": "refs/heads/main", "GITHUB_REF_PROTECTED": "true",
            "GITHUB_SHA": WORKFLOW_SHA, "GITHUB_WORKFLOW_SHA": WORKFLOW_SHA,
            "GITHUB_WORKFLOW_REF": f"{status.REPO}/{status.WORKFLOW}@refs/heads/main"}
DISPATCH_ROUTE = "actions/runs/19"
COMPARE_ROUTE = f"compare/{WORKFLOW_SHA}...{MAIN_TIP}?per_page=1&page=1"
VERSION = "11111111-1111-1111-1111-111111111111"
DEPLOYMENT = "22222222-2222-2222-2222-222222222222"
APP = "33333333-3333-3333-3333-333333333333"
ROLLOUT = "44444444-4444-4444-4444-444444444444"
IMAGE = f"registry.cloudflare.com/{ACCOUNT}/{status.APPLICATION}@sha256:" + "d" * 64
DEPLOYMENTS = f"/workers/scripts/{status.WORKER}/deployments"
VERSION_DETAIL = f"/workers/scripts/{status.WORKER}/versions/{VERSION}"
APPS = "/containers/applications"
ROLLOUTS = f"{APPS}/{APP}/rollouts?limit=100"
ROLLOUT_DETAIL = f"{APPS}/{APP}/rollouts/{ROLLOUT}"
SECRET_SENTINEL = "must-not-reach-any-receipt"

FINGERPRINT_FIXTURE = Path(__file__).resolve().parents[2] / "wrangler/test/fixtures/staging-database-fingerprint.json"
FINGERPRINT = json.loads(FINGERPRINT_FIXTURE.read_text())["fingerprint"]

def plan_fixture():
    path = Path(__file__).with_name("fixtures") / "staging_recovery_status_plan.json"
    return json.loads(path.read_text())

def archive_fixture(content):
    info = BytesIO()
    with ZipFile(info, "w", compression=ZIP_DEFLATED) as archive:
        archive.writestr("staging-migrate-manifest.json", content)
    return info.getvalue()

def github_fixture():
    route = "actions/runs/13"
    repo = {"full_name": status.REPO}
    raw = archive_fixture(json.dumps(plan_fixture()))
    return {
        route: {"id": 13, "path": status.PLAN_WORKFLOW, "event": "workflow_dispatch", "head_branch": "main",
                "head_sha": "b" * 40, "status": "completed", "conclusion": "success", "run_attempt": 1,
                "repository": repo, "head_repository": repo},
        f"{route}/attempts/1/jobs?per_page=4": {"total_count": 3, "jobs": [
            {"name": f"staging-migrate ({name})", "conclusion": verdict}
            for name, verdict in (("plan", "success"), ("claim", "skipped"), ("apply", "skipped"))
        ]},
        f"{route}/artifacts?per_page=2": {"total_count": 1, "artifacts": [
            {"name": status.PLAN_ARTIFACT, "id": 17, "expired": False, "size_in_bytes": len(raw),
             "digest": f"sha256:{sha256(raw).hexdigest()}"}
        ]},
        "actions/artifacts/17/zip": raw,
    }

def dispatch_fixture():
    repo = {"id": 1396224242, "full_name": status.REPO}
    return {
        DISPATCH_ROUTE: {"id": 19, "run_attempt": 1, "head_sha": WORKFLOW_SHA, "head_branch": "main",
                         "event": "workflow_dispatch", "path": f"{status.WORKFLOW}@main",
                         "repository": repo.copy(), "head_repository": repo.copy()},
        "branches/main": {"protected": True, "commit": {"sha": MAIN_TIP}},
        COMPARE_ROUTE: {"status": "ahead", "behind_by": 0, "ahead_by": 1,
                        "base_commit": {"sha": WORKFLOW_SHA}, "merge_base_commit": {"sha": WORKFLOW_SHA},
                        "files": [{"status": "added", "filename": "wrangler/test/staging-stop.test.ts"},
                                  {"status": "modified", "filename": "scripts/ci/test_workflows.py"},
                                  {"status": "modified", "filename":
                                   "scripts/ci/fixtures/production_ownership_status_provider.json"}]},
    }

def provider_fixture():
    path = Path(__file__).with_name("fixtures") / "staging_recovery_status_provider.json"
    return json.loads(path.read_text())

class StagingRecoveryStatusTests(unittest.TestCase):
    def setUp(self):
        self.plan = status.plan_projection(plan_fixture())
        self.routes = provider_fixture()
        self.state = {
            "deploymentId": VERSION, "running": False,
            "owner": {"phase": "active", "deploymentId": VERSION, "epoch": 7, "actor": SECRET_SENTINEL},
        }

    def observe(self, update=lambda: None, *, env=ENV):
        reads = []
        routes = self.routes

        class Provider:
            def api(self, path):
                reads.append(path)
                return deepcopy(routes[path])

        def ownership(token, fingerprint):
            expected = FINGERPRINT if self.plan is not None else None
            self.assertEqual((token, fingerprint), (CONTROL["OWNERSHIP_CONTROL_TOKEN"], expected))
            self.assertEqual(reads, [DEPLOYMENTS, VERSION_DETAIL, APPS, ROLLOUTS, ROLLOUT_DETAIL])
            update()
            return self.state

        return status.read_status(env, self.plan, client_factory=lambda *args, **kwargs: Provider(), read=ownership)

    def test_ownership_get_uses_fixed_origin_and_refuses_oversize_or_duplicate_fields(self):
        case = self

        class Response(BytesIO):
            status = 200

        for raw, code in ((b" " * (status.MAX_OWNER + 1), "ownership_response_too_large"),
                          (b'{"running":true,"running":false}', "invalid_json")):
            class Opener:
                def open(self, request, timeout):
                    case.assertEqual(request.get_method(), "GET")
                    case.assertEqual(request.get_header("User-agent"), status.USER_AGENT)
                    case.assertEqual(request.full_url, f"{status.ORIGIN}/internal/ownership?runtime_db_fingerprint={FINGERPRINT}")
                    case.assertEqual(timeout, 15)
                    return Response(raw)

            with self.subTest(code=code), self.assertRaisesRegex(status.GateError, f"^{code}$"):
                status.read_ownership(CONTROL["OWNERSHIP_CONTROL_TOKEN"], FINGERPRINT, opener=Opener())

    def test_plan_archive_refuses_wrong_digest_malformed_and_oversized_members(self):
        for raw, code in ((archive_fixture(b"{}"), "plan_archive_digest_mismatch"),
                          (archive_fixture(b'{"role":0,"role":1}'), "invalid_json"),
                          (archive_fixture(b" " * (status.MAX_PLAN + 1)), "invalid_plan_archive")):
            digest = "f" * 64 if code == "plan_archive_digest_mismatch" else sha256(raw).hexdigest()
            with self.subTest(code=code), self.assertRaisesRegex(status.GateError, f"^{code}$"):
                status.plan_manifest(raw, f"sha256:{digest}")
