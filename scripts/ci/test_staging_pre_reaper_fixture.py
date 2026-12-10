"""Exercise the dormant sweep with disposable in-memory PRE resources."""

from dataclasses import replace
from pathlib import Path
import sys
import unittest
from unittest.mock import call, patch

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
    from pre_cleanup_run import CleanupRunStatus, classify_cleanup_run
    from pre_sweep import SweepError, sweep_target
    from pre_target import Inventory, Resource, Target
    from pre_sweep import CleanupReadback

READS = ("status", "inventory")
OPERATIONS = ("revoke_write_access", "delete_worker", "stop_container", "delete_container")
RUN_SHA = "a" * 40
RUN_WORKFLOW_ID = 17
RUN_PATH = ".github/workflows/staging-pre-qualification.yml"

def run_record():
    repository = {"id": 1396224242, "full_name": "TogetherWeOwn/two-bot-next"}
    return {"id": 42, "workflow_id": RUN_WORKFLOW_ID, "run_attempt": 1, "path": RUN_PATH,
            "head_sha": RUN_SHA, "head_branch": "main", "event": "workflow_dispatch",
            "repository": repository, "head_repository": repository.copy(),
            "status": "completed", "conclusion": "success"}

def run_status(target, run):
    return classify_cleanup_run(target, run, expected_workflow_id=RUN_WORKFLOW_ID, expected_head_sha=RUN_SHA)

class CleanupRunFixtureTests(unittest.TestCase):
    def setUp(self):
        self.target = Target("pre-fixture-first", 42, 1_800_000_000, "0473/0465")

class SyntheticStaging:
    def __init__(self, target):
        self.snapshot = Inventory(
            target, Resource(target.worker_name, target.worker_name),
            Resource(target.container_name, "12345678-1234-4234-8234-123456789abc"),
            instance_count=1, assigned_count=1, write_access=True, complete=True, startup_settled=True,
        )
        self.status = "terminal"
        self.unconfirmed = None
        self.events = []

    def run_status(self, target):
        self.events.append(("status", target))
        return self.status

    def inventory(self, target):
        self.events.append(("inventory", target))
        return self.snapshot

    def cleanup_inventory(self, target, *, request):
        return CleanupReadback(self.inventory(target), request)

    def apply(self, target, action):
        self.events.append((action.operation, target, action.name, action.id))
        if action.operation == self.unconfirmed:
            return False
        changes = {
            "revoke_write_access": {"write_access": False},
            "delete_worker": {"worker": None},
            "delete_container": {"container": None},
        }
        self.snapshot = replace(self.snapshot, **changes[action.operation])
        return True

    def stop_container(self, target, action):
        self.events.append(("stop_container", target, action.name, action.id))
        self.snapshot = replace(self.snapshot, instance_count=0, assigned_count=0)
        return self.snapshot

class PreReaperFixtureTests(unittest.TestCase):
    def setUp(self):
        self.target = Target("pre-fixture-first", 42, 1_800_000_000, "0473/0465")

    def sweep(self, staging, *, now=None):
        return sweep_target(self.target, staging, now=self.target.started_at + 1 if now is None else now)

    def refused(self, staging, reason, *, operations=(), now=None):
        with self.assertRaisesRegex(SweepError, reason):
            self.sweep(staging, now=now)
        self.assertEqual(tuple(event[0] for event in staging.events), READS + operations)

    def test_active_run_is_spared_and_unknown_status_fails_closed(self):
        staging = SyntheticStaging(self.target)
        staging.status = "active"
        self.assertEqual(self.sweep(staging), "spared")
        self.assertEqual(tuple(event[0] for event in staging.events), READS)
        staging.status = "unknown"
        staging.events.clear()
        self.refused(staging, "^PRE cleanup authorization could not be verified$", now=self.target.expires_at)

    def test_unrelated_names_and_reservations_never_reach_the_adapter(self):
        foreign = replace(self.target, run_id=43)
        for mismatch in (
            {"target": foreign},
            {"worker": Resource("two-bot-next-staging", "two-bot-next-staging")},
            {"container": Resource(foreign.container_name, "12345678-1234-4234-8234-123456789def")},
            {"complete": False},
        ):
            with self.subTest(mismatch=mismatch):
                staging = SyntheticStaging(self.target)
                staging.snapshot = replace(staging.snapshot, **mismatch)
                self.refused(staging, "^PRE cleanup authorization could not be verified$")

    def test_unconfirmed_revocation_or_delete_stops_the_sweep(self):
        for index, operation in enumerate(OPERATIONS):
            if operation == "stop_container":
                continue
            with self.subTest(operation=operation):
                staging = SyntheticStaging(self.target)
                staging.unconfirmed = operation
                self.refused(staging, "^PRE cleanup operation was not confirmed$",
                             operations=OPERATIONS[:index + 1])

    def test_cleanup_rejects_replayed_absence(self):
        staging = SyntheticStaging(self.target)
        present = staging.snapshot
        staging.snapshot = replace(present, worker=None, container=None, instance_count=0,
                                   assigned_count=0, write_access=False)
        earlier = staging.inventory(self.target)
        staging.snapshot = present
        staging.events.clear()

        error = "^PRE cleanup readback could not be verified$"
        with patch.object(staging, "inventory", return_value=earlier), \
             patch.object(staging, "cleanup_inventory", return_value=earlier):
            with self.assertRaisesRegex(SweepError, error):
                self.sweep(staging)
        self.assertEqual(staging.events, [("status", self.target)])

        # A successful earlier cleanup of the same reservation cannot be replayed.
        staging.snapshot = earlier
        observations = []
        observe = staging.cleanup_inventory

        def capture(target, *, request):
            readback = observe(target, request=request)
            observations.append(readback)
            return readback

        with patch.object(staging, "cleanup_inventory", side_effect=capture):
            self.assertEqual(self.sweep(staging), "cleared")
        with patch.object(staging, "cleanup_inventory", return_value=observations[0]):
            with self.assertRaisesRegex(SweepError, error):
                self.sweep(staging)

        # Even a current request cannot attest absence for a different reservation.
        sibling = replace(self.target, scope="pre-fixture-other")
        self.assertEqual(sibling.container_name, self.target.container_name)
        foreign = replace(earlier, target=sibling)
        with patch.object(staging, "cleanup_inventory",
                          side_effect=lambda target, *, request: CleanupReadback(foreign, request)):
            with self.assertRaisesRegex(SweepError, error):
                self.sweep(staging)
        self.assertEqual(self.sweep(staging), "cleared")
