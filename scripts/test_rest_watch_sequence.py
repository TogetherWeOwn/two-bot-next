import copy
import unittest

from rest_evidence_continuity import EvidenceError, MAX_COUNTER
from rest_watch_collection import CollectionDeadline
from rest_watch_sequence import SampleSequence
from rest_watch_window_policy import EvidenceGate

class SampleSequenceTest(unittest.TestCase):
    def setUp(self):
        self.binding = {"environment": "production", "sha": "a" * 40,
                        "build": "build", "deployment": "deploy", "worker": "worker",
                        "image": "sha256:" + "b" * 64, "run": 12, "attempt": 1,
                        "challenge": "run-challenge"}
        self.anchor = self.sample(1000, 10, 10)
        self.current = self.sample(2000, 20, 20)
        self.state = (copy.deepcopy(self.anchor), {"tick": 10})
        self.verified = []
        self.claims = 0

    def sample(self, wall, tick, count):
        return {"binding": copy.deepcopy(self.binding), "incarnation": "1" * 32,
                "start_ms": wall, "end_ms": wall + 10, "monotonic_ms": tick,
                "series": [{"route": "GET /a", "result": "2xx", "count": count}]}

    def verify(self, sample, proof, expected):
        self.verified.append(copy.deepcopy(proof))
        return proof == {"tick": sample["monotonic_ms"]} and expected == self.binding

    def ledger(self, previous, old_proof, sample, proof, expected, limits):
        self.claims += 1
        if (previous, old_proof) != self.state or expected != self.binding:
            return False
        self.state = (copy.deepcopy(sample), copy.deepcopy(proof))
        return True

    def bounded_claim(self, reading, *claim):
        wall, tick, domain = reading
        limits = claim[-1]
        if (domain != limits["clock_domain"]
                or not limits["wall_not_before"] <= wall <= limits["wall_deadline"]
                or not limits["tick_not_before"] <= tick <= limits["tick_deadline"]):
            return False
        return self.ledger(*claim)

    def sequence(self, ledger=None, verifier=None):
        return SampleSequence(self.anchor, {"tick": 10}, self.binding,
                              ledger if ledger is not None else self.ledger,
                              verifier if verifier is not None else self.verify)

    def accept(self, sequence, sample=None, proof=None, tick=20):
        return sequence.accept(self.current if sample is None else sample,
                               {"tick": 20} if proof is None else proof,
                               now_ms=4000, monotonic_ms=tick,
                               before_claim=lambda current: {
                                   "clock_domain": "clock", "wall_not_before": 4000,
                                   "tick_not_before": tick,
                                   "wall_deadline": current["end_ms"] + 30000,
                                   "tick_deadline": current["monotonic_ms"] + 30000})

    def test_original_proofs_and_atomic_compare_and_swap(self):
        first, competing = self.sequence(), self.sequence()
        result = self.accept(first)
        self.assertEqual(self.verified, [{"tick": 10}, {"tick": 20}])
        result["series"][0]["count"] = 0
        self.current["series"][0]["count"] = 99
        next_sample = self.sample(3000, 30, 30)
        self.accept(first, next_sample, {"tick": 30}, tick=30)
        self.assertEqual(self.verified[-2:], [{"tick": 20}, {"tick": 30}])
        with self.assertRaises(EvidenceError):
            self.accept(competing, self.sample(2000, 20, 20))
        self.assertEqual(self.state[0], next_sample)
        self.assertEqual(self.claims, 3)

    def test_failures_are_terminal_and_do_not_claim_invalid_samples(self):
        for case in ("proof", "counter", "identity", "verifier_exception", "ledger_false", "ledger_exception"):
            with self.subTest(case=case):
                self.setUp()
                endpoint = copy.deepcopy(self.current)
                if case == "counter":
                    endpoint["series"][0]["count"] = 9
                if case == "identity":
                    endpoint["incarnation"] = "2" * 32
                def fail(*args):
                    raise RuntimeError("private dependency detail")
                ledger = (lambda *args: False) if case == "ledger_false" else (fail if case == "ledger_exception" else None)
                sequence = self.sequence(ledger=ledger, verifier=fail if case == "verifier_exception" else None)
                with self.assertRaises(EvidenceError) as error:
                    self.accept(sequence, endpoint, {"tick": 99} if case == "proof" else {"tick": 20})
                self.assertNotIn("private dependency detail", str(error.exception))
                self.assertEqual(self.claims, 0)
                with self.assertRaisesRegex(EvidenceError, "terminal"):
                    self.accept(sequence)

    def test_interrupted_ledger_is_terminal_before_or_after_commit(self):
        for commit in (False, True):
            with self.subTest(commit=commit):
                self.setUp()
                def interrupted(*args):
                    if commit:
                        self.ledger(*args)
                    raise KeyboardInterrupt()
                sequence = self.sequence(ledger=interrupted)
                with self.assertRaises(KeyboardInterrupt):
                    self.accept(sequence)
                verified = copy.deepcopy(self.verified)
                with self.assertRaisesRegex(EvidenceError, "terminal"):
                    self.accept(sequence)
                self.assertEqual(self.verified, verified)
                self.assertEqual(self.claims, int(commit))

    def gate(self, clock, ledger=None, cutoff=30020):
        return EvidenceGate(self.sequence(ledger=ledger), clock, "clock", cutoff)

    def test_late_ledger_refusal_or_success_is_terminal_without_retry(self):
        for commit_tick in (100, 101):
            with self.subTest(commit_tick=commit_tick):
                self.setUp()
                reading = [4000, 20, "clock"]
                attempts = []
                def ledger(*args):
                    attempts.append(args)
                    reading[1] = commit_tick
                    committed = self.bounded_claim(reading, *args)
                    reading[1] = 101
                    return committed
                gate = self.gate(lambda: tuple(reading), ledger=ledger, cutoff=100)
                with self.assertRaises(EvidenceError):
                    gate.observe(self.current, {"tick": 20})
                with self.assertRaisesRegex(EvidenceError, "terminal"):
                    gate.observe(self.current, {"tick": 20})
                self.assertEqual(len(attempts), 1)
                self.assertEqual(self.state, (self.current, {"tick": 20}) if commit_tick == 100
                                 else (self.anchor, {"tick": 10}))

class CollectionDeadlineTest(unittest.TestCase):
    def gate(self, reading, *, sample=100, window=50000, end=60000):
        return CollectionDeadline(clock=lambda: tuple(reading), clock_domain="clock",
                                  last_sample_tick=sample, window_deadline=window,
                                  watch_end=end)
