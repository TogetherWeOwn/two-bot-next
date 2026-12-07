import copy
import json
import unittest

from rest_evidence_continuity import EvidenceError, MAX_COUNTER
from rest_watch_controls import ControlGuard
from rest_watch_handoff import claim_handoff, claim_recovery
from rest_watch_window_policy import EvidenceGate

class HandoffTest(unittest.TestCase):
    def setUp(self):
        self.binding = {"environment": "production", "sha": "a" * 40,
                        "build": "build", "deployment": "deploy", "worker": "worker",
                        "image": "sha256:" + "b" * 64, "run": 1, "attempt": 1,
                        "challenge": "challenge"}
        previous = dict(self.binding, deployment="old", challenge="old")
        def sample(binding, tick, count):
            return {"binding": copy.deepcopy(binding), "incarnation": "1" * 32,
                    "start_ms": tick, "end_ms": tick + 1, "monotonic_ms": tick,
                    "series": [{"route": "GET /a", "result": "2xx", "count": count}]}
        self.record = {"kind": "sparse_rest_watch_handoff", "version": 1,
                       "contract": "v1", "handoff_id": "handoff", "clock_domain": "clock",
                       "mutation_tick": 50000, "transition_tick": 80000, "snapshot": "snapshot",
                       "candidate_expected": self.binding,
                       "prior": {"expected": previous, "samples": [sample(previous, 20000, 0),
                                                                       sample(previous, 40000, 10)],
                                 "proofs": ["prior-start", "prior-end"]},
                       "initial": {"expected": self.binding, "samples": [sample(self.binding, 51000, 0),
                                                                            sample(self.binding, 79000, 10)],
                                   "proofs": ["initial-start", "initial-end"]},
                       "routes": ["GET /a"], "baseline": {"global": [0, 10], "GET /a": [0, 10]},
                       "evidence": {"reference": "verified-by-handoff-adapter"}}
        self.claimed = set()

    def claim(self, record, limits):
        if record["handoff_id"] in self.claimed:
            return False
        self.claimed.add(record["handoff_id"])
        return True

    def start(self, record=None, **overrides):
        args = {"clock": lambda: (80001, 80000, "clock"), "clock_domain": "clock",
                "verify_handoff": lambda item: True, "claim": self.claim,
                "ledger": lambda *args: True, "verify_sample": lambda sample, proof, expected: True}
        args.update(overrides)
        return claim_handoff(json.dumps(record or self.record).encode(), **args)

    def test_claim_initializes_inactive_components_and_rejects_second_consumer(self):
        transitions = []
        _, sequence, schedule = self.start(ledger=lambda *args: transitions.append(args) or True)
        endpoint = copy.deepcopy(self.record["initial"]["samples"][1])
        endpoint.update(start_ms=90000, end_ms=90001, monotonic_ms=90000)
        gate = EvidenceGate(sequence, lambda: (90001, 90000, "clock"), "clock", schedule.end)
        self.assertEqual(gate.observe(endpoint, "next-proof"), endpoint)
        self.assertEqual(transitions[0][0], self.record["initial"]["samples"][1])
        self.assertEqual(transitions[0][1], "initial-end")
        self.assertEqual(schedule.end, 1880000)
        self.assertFalse(schedule.complete)
        with self.assertRaises(EvidenceError):
            self.start()

    def test_invalid_inputs_fail_before_claim(self):
        for case in ("clock", "stale", "baseline", "sparse", "wrong_binding", "proof", "missing_verifier"):
            with self.subTest(case=case):
                record = copy.deepcopy(self.record)
                overrides = {}
                if case == "clock":
                    overrides["clock_domain"] = "different"
                elif case == "stale":
                    overrides["clock"] = lambda: (109002, 109001, "clock")
                elif case == "baseline":
                    record["baseline"]["global"] = [0, 11]
                elif case == "sparse":
                    record["initial"]["samples"][1]["series"][0]["count"] = 9
                elif case == "wrong_binding":
                    record["initial"]["samples"][1]["binding"]["attempt"] = 2
                elif case == "proof":
                    record["initial"]["proofs"][0] = None
                else:
                    overrides["verify_handoff"] = None
                with self.assertRaises(EvidenceError):
                    self.start(record, **overrides)
                self.assertFalse(self.claimed)

    def test_claim_error_or_ambiguous_result_does_not_prove_no_transfer(self):
        for outcome in (None, 1, ValueError("private")):
            with self.subTest(outcome=outcome):
                transferred = []
                def claim(record, limits):
                    transferred.append(record["handoff_id"])
                    if isinstance(outcome, Exception):
                        raise outcome
                    return outcome
                with self.assertRaises(EvidenceError) as caught:
                    self.start(claim=claim)
                self.assertEqual(transferred, ["handoff"])
                self.assertNotIn("private", str(caught.exception))

    def test_rejected_or_raising_dependencies_never_claim(self):
        def fail(*args):
            raise ValueError("untrusted detail")
        for overrides in ({"verify_sample": lambda *args: False}, {"verify_sample": fail},
                          {"verify_handoff": fail}, {"ledger": None}, {"claim": None}):
            with self.subTest(overrides=overrides):
                with self.assertRaises(EvidenceError) as caught:
                    self.start(**overrides)
                self.assertNotIn("untrusted detail", str(caught.exception))
                self.assertFalse(self.claimed)

    def test_raw_input_is_bounded_and_duplicate_keys_are_refused(self):
        options = dict(clock=lambda: (80001, 80000, "clock"), clock_domain="clock",
                       verify_handoff=lambda item: True, claim=self.claim,
                       ledger=lambda *args: True, verify_sample=lambda *args: True)
        nonfinite = copy.deepcopy(self.record)
        nonfinite["evidence"]["value"] = float("nan")
        for raw in (b" " * 65537, b'{"kind": 1, "kind": 2}', b"\xff",
                    json.dumps(nonfinite).encode()):
            with self.subTest(size=len(raw)):
                with self.assertRaises(EvidenceError):
                    claim_handoff(raw, **options)
                self.assertFalse(self.claimed)

class RecoveryClaimTest(unittest.TestCase):
    def setUp(self):
        self.binding = {key: key for key in (
            "contract", "handoff_id", "handoff_digest", "environment", "candidate", "prior",
            "challenge", "snapshot_digest", "operation_id", "claimant", "incarnation", "owner", "clock_domain")}
        candidate = {"environment": "production", "sha": "a" * 40, "build": "build",
                     "deployment": "deploy", "worker": "worker", "image": "sha256:" + "b" * 64,
                     "run": 1, "attempt": 1, "challenge": "challenge"}
        self.binding.update(run=1, attempt=1, generation=1, environment="production",
                            candidate=candidate, prior=dict(candidate, deployment="old"),
                            handoff_digest="sha256:" + "c" * 64, snapshot_digest="sha256:" + "d" * 64)
        self.record = {"kind": "sparse_rest_watch_recovery_claim", "version": 1,
                       "binding": copy.deepcopy(self.binding),
                       "timing": {"policy": "policy", "origin": "origin", "cutoffs": [
                           {"wall_ms": 200, "tick_ms": 190}, {"wall_ms": 180, "tick_ms": 210}]},
                       "evidence": {key: key for key in
                                    ("readback", "controller_fence", "external_fence", "checkpoint")}}
        self.calls = []

    def start(self, record=None, **kwargs):
        options = {"expected": self.binding, "clock": lambda: (100, 100, "clock_domain"),
                   "verify_recovery": lambda *args: True,
                   "claim": lambda record, limits: self.calls.append((record, limits)) or True}
        options.update(kwargs)
        return claim_recovery(json.dumps(self.record if record is None else record).encode(), **options)

    def test_missing_or_conflicting_prerequisites_fail_before_claim(self):
        for case in ("binding", "generation", "bool_generation", "timing", "fence", "checkpoint", "auth"):
            with self.subTest(case=case):
                record = copy.deepcopy(self.record)
                options = {}
                if case == "binding":
                    record["binding"]["operation_id"] = "other"
                elif case == "generation":
                    record["binding"]["generation"] = 2
                elif case == "bool_generation":
                    record["binding"]["generation"] = True
                elif case == "timing":
                    record["timing"]["cutoffs"] = []
                elif case == "fence":
                    record["evidence"].pop("external_fence")
                elif case == "checkpoint":
                    record["evidence"]["checkpoint"] = True
                else:
                    options["verify_recovery"] = lambda *args: False
                with self.assertRaises(EvidenceError):
                    self.start(record, **options)
                self.assertFalse(self.calls)

class ControlGuardTest(unittest.TestCase):
    def setUp(self):
        self.tick = 100
        self.domain = "clock"
        self.controls = {"readiness": True, "journeys": True, "ownership": True}
        self.record = {"handoff_id": "handoff"}
        self.verify = lambda controls, record, tick: True

    def guard(self):
        return ControlGuard(self.record, 100, "clock",
                            lambda: (self.tick, self.domain), self.verify)

    def test_decision_uses_authenticated_snapshot(self):
        self.controls["ownership"] = False
        seen = []
        def verify(controls, record, tick):
            seen.append(copy.deepcopy(controls))
            self.controls["ownership"] = True
            return True
        self.verify = verify
        guard = self.guard()
        self.tick = 101
        with self.assertRaises(EvidenceError):
            guard.observe(self.controls, deadline=20000)
        self.assertFalse(seen[0]["ownership"])
        self.assertTrue(guard.failed)

    def test_invalid_observations_and_clock_are_terminal(self):
        for case in ("missing", "bool", "gap", "domain", "deadline", "rejected", "error"):
            with self.subTest(case=case):
                self.tick, self.domain = 101, "clock"
                self.verify = lambda *args: True
                if case == "rejected":
                    self.verify = lambda *args: 1
                if case == "error":
                    def fail(*args):
                        raise ValueError("private provider details")
                    self.verify = fail
                guard = self.guard()
                controls = copy.deepcopy(self.controls)
                if case == "missing":
                    controls.pop("ownership")
                if case == "bool":
                    controls["journeys"] = 1
                if case == "gap":
                    self.tick = 10101
                if case == "domain":
                    self.domain = "other"
                deadline = 100 if case == "deadline" else 20000
                with self.assertRaises(EvidenceError):
                    guard.observe(controls, deadline=deadline)
                with self.assertRaises(EvidenceError):
                    guard.observe(self.controls, deadline=20000)

    def test_ownership_and_journey_failure_are_terminal(self):
        for key in ("ownership", "journeys"):
            with self.subTest(key=key):
                self.tick = 101
                guard = self.guard()
                controls = dict(self.controls, **{key: False})
                with self.assertRaises(EvidenceError):
                    guard.observe(controls, deadline=20000)
                self.assertTrue(guard.failed)
