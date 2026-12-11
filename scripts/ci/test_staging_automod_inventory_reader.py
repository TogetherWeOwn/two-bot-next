"""Synthetic GitHub run and ZIP evidence for the dormant inventory reader."""

from contextlib import redirect_stderr, redirect_stdout
from copy import deepcopy
from hashlib import sha256
from io import BytesIO, StringIO
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch
from zipfile import ZIP_DEFLATED, ZipFile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import staging_automod_inventory_reader as reader
from rollback_proof import ProofError, REPO
import staging_recovery_status
from staging_rollout import GateError
from test_staging_recovery_status import ENV, VERSION, provider_fixture

SHA, TIP = "a" * 40, "b" * 40
RUN = "1234"
RUN_ROUTE = f"actions/runs/{RUN}"
LIST_ROUTE = f"{RUN_ROUTE}/artifacts?per_page=2"
ZIP_ROUTE = "actions/artifacts/42/zip"
COMPARE_ROUTE = f"compare/{SHA}...{TIP}?per_page=1&page=1"

def inventory_receipt(plan, *, running=False):
    routes = provider_fixture()

    class Provider:
        def api(self, path):
            return deepcopy(routes[path])

    def ownership(_token, fingerprint):
        return {"deploymentId": VERSION, "running": running,
                "owner": {"deploymentId": VERSION, "phase": "active", "epoch": 7},
                "runtimeDatabaseFingerprint": fingerprint}

    return staging_recovery_status.read_status(
        ENV, staging_recovery_status.checked_plan_summary(plan),
        client_factory=lambda *args, **kwargs: Provider(), read=ownership)

def receipt(plan=None, **fields):
    return {**inventory_receipt(plan), "workflow_sha": SHA, "workflow_run_id": int(RUN),
            "observed_at": "2026-11-25T12:00:00.123456+00:00", **fields}

class InventoryReaderTests(unittest.TestCase):
    def setUp(self):
        self.requests = []
        repository = {"id": reader.REPOSITORY_ID, "full_name": REPO}
        self.run_record = {"id": int(RUN), "path": reader.WORKFLOW, "head_branch": "main",
                           "head_sha": SHA, "event": "workflow_dispatch", "status": "completed",
                           "conclusion": "success", "run_attempt": 1, "repository": dict(repository),
                           "head_repository": dict(repository)}
        self.artifact = {"id": 42, "name": f"staging-recovery-status-{RUN}-1", "expired": False}
        self.listing = {"total_count": 1, "artifacts": [self.artifact]}
        self.routes = {RUN_ROUTE: self.run_record, "branches/main": {"protected": True, "commit": {"sha": SHA}},
                       LIST_ROUTE: self.listing}
        self.archive(json.dumps(receipt()))

    def api(self, path, *, binary=False):
        self.requests.append((path, binary))
        self.assertEqual(binary, path == ZIP_ROUTE)
        return self.routes[path]

    def archive(self, content, *, member="staging-recovery-status.json", extra=False):
        buffer = BytesIO()
        with ZipFile(buffer, "w", compression=ZIP_DEFLATED) as archive:
            archive.writestr(member, content)
            if extra:
                archive.writestr("extra.json", "{}")
        raw = self.routes[ZIP_ROUTE] = buffer.getvalue()
        self.artifact.update(size_in_bytes=len(raw), digest="sha256:" + sha256(raw).hexdigest())

    def read(self):
        return reader.read_inventory(SHA, RUN, self.api)

    def test_refuses_wrong_run_producer_attempt_or_completion(self):
        for sha, run in (("main", RUN), (SHA, "0"), (SHA, "01234"), (SHA, str(2**53))):
            with self.subTest(sha=sha, run=run), self.assertRaises(GateError):
                reader.read_inventory(sha, run, self.api)
        self.assertEqual(self.requests, [])
        for change in (
            {"id": int(RUN) + 1}, {"head_sha": TIP}, {"run_attempt": 2}, {"run_attempt": True},
            {"path": ".github/workflows/staging-automod-preview.yml"}, {"path": reader.WORKFLOW + "@other"},
            {"status": "in_progress"}, {"conclusion": "failure"}, {"event": "push"}, {"head_branch": "topic"},
            {"repository": {"id": 21, "full_name": REPO}}, {"head_repository": {"id": 21, "full_name": REPO}},
        ):
            with self.subTest(change=change):
                self.setUp()
                self.run_record.update(change)
                with self.assertRaises((GateError, ProofError)):
                    self.read()
                self.assertEqual(self.requests, [(RUN_ROUTE, False)])

    def test_requires_protected_main_and_proved_ancestry_if_it_advanced(self):
        branch = self.routes["branches/main"]
        branch["protected"] = False
        with self.assertRaises(GateError):
            self.read()
        branch.update(protected=True, commit={"sha": TIP})
        comparison = self.routes[COMPARE_ROUTE] = {
            "status": "ahead", "behind_by": 0, "ahead_by": 1,
            "merge_base_commit": {"sha": SHA}, "base_commit": {"sha": SHA},
        }
        self.assertEqual(self.read()["workflow_sha"], SHA)
        for change in ({"merge_base_commit": {"sha": "c" * 40}}, {"status": "diverged"}, {"behind_by": 1}):
            with self.subTest(change=change), self.assertRaises(GateError):
                self.routes[COMPARE_ROUTE] = {**comparison, **change}
                self.read()

    def test_refuses_bad_archive_partial_receipt_or_mismatched_payload(self):
        complete = json.dumps(receipt())
        cases = [
            (complete, {"member": "different.json"}), (complete, {"extra": True}), ("{", {}),
            ('{"workflow_sha":"wrong",' + complete[1:], {}),
            (json.dumps({**receipt(), "workflow_sha": TIP}), {}),
            (json.dumps({**receipt(), "workflow_run_id": int(RUN) + 1}), {}),
            (json.dumps({**receipt(), "ownership": {"phase": "active", "epoch": 7}}), {}),
            (json.dumps({**receipt(), "verification": "full_tuple"}), {}),
            (json.dumps({key: value for key, value in receipt().items() if key != "container"}), {}),
        ]
        for content, options in cases:
            with self.subTest(content=content, options=options), self.assertRaises(GateError):
                self.archive(content, **options)
                self.read()
        self.archive(complete)
        self.artifact["size_in_bytes"] += 1
        with self.assertRaises(GateError):
            self.read()
        self.archive(complete)
        self.artifact["digest"] = "sha256:" + "0" * 64
        self.assert_cli_refusal()

    def assert_cli_refusal(self):
        stdout, stderr = StringIO(), StringIO()
        with redirect_stdout(stdout), redirect_stderr(stderr):
            self.assertEqual(reader.main([SHA, RUN], self.api), 1)
        self.assertEqual(stdout.getvalue(), "")
        self.assertEqual(stderr.getvalue(), "Staging inventory evidence unconfirmed\n")
