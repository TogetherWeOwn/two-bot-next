from dataclasses import replace
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
    from pre_native_egress import (
        COLD, FAULTS, KEEPALIVE, Endpoint, EgressObservation,
        LaunchObservation, Listener, Policy, PolicyObservation, Process,
        Reservation, verify_effective_launch_controls,
    )
    from pre_target import Target, TargetError

DIGEST = "sha256:" + "a" * 64
FIRST = Reservation(Target("pre-fixture-first", 21, 1_800_000_000, "0473/0465"),
                    Endpoint("tcp", "192.0.2.10", 5432))
RETAINED = Reservation(Target("pre-fixture-retained", 22, 1_800_000_000, "0475/0465"),
                       Endpoint("tcp", "2001:db8::10", 5432))
DENIED = frozenset(("dns", "direct_ipv4", "direct_ipv6", "https_wss"))
OTHER_POSTGRES = {FIRST.target: RETAINED.postgres, RETAINED.target: FIRST.postgres}

class Trace:
    def fields(self, attempt, *, namespace=None):
        reservation = FIRST if attempt.target == FIRST.target else RETAINED
        replacement = attempt.path == KEEPALIVE
        namespace = namespace or f"net:{reservation.target.run_id}"
        fault = attempt.fault or attempt.baseline_for
        offset = 100 * (FAULTS.index(fault) + 1) if fault else 0
        event = offset + (20 if replacement else 5 if attempt.fault else 10)
        return reservation.postgres, namespace, 197 if attempt.baseline_for == "missing_listener" else event - 8, event

    def policy(self, attempt):
        postgres, namespace, generation, _ = self.fields(attempt)
        policy = Policy(namespace, generation, generation + 6, True, (postgres,)) if attempt.fault != "missing_policy" else None
        return PolicyObservation(attempt, policy)

    def probe(self, attempt):
        postgres, namespace, generation, event = self.fields(attempt)
        ready_at = 19 if attempt.path == COLD and attempt.fault == "missing_policy" else event - 1
        listener = Listener(namespace, "127.0.0.1:8081", ready_at) if attempt.fault != "missing_listener" else None
        forced_from = event - 10 if attempt.path == KEEPALIVE else None
        process, egress = None, None
        if attempt.fault is None:
            process = Process(namespace, generation, DIGEST, "ws://127.0.0.1:8081", "http://127.0.0.1:8081")
            egress = EgressObservation(namespace, generation, DENIED, postgres)
        return LaunchObservation(attempt, attempt.path, namespace, event, forced_from, listener, process,
                                 attempt.fault, int(process is not None), 0, egress)

class EffectiveLaunchControlsTests(unittest.TestCase):
    def setUp(self):
        self.trace = Trace()

    def verify(self, retained=RETAINED, digest=DIGEST):
        return verify_effective_launch_controls(FIRST, retained, digest=digest,
                                                observe_policy=self.trace.policy, probe=self.trace.probe)

    def rejects(self, reason, *, policy=None, launch=None, path=COLD, fault=None, baseline_for=None):
        def change(mutate, reading):
            a = reading.attempt
            return mutate(reading) if mutate and (a.target, a.path, a.fault, a.baseline_for) == trial else reading
        read_policy, read_launch = self.trace.policy, self.trace.probe
        for target in (FIRST.target, RETAINED.target):
            trial = (target, path, fault, baseline_for)
            with (self.subTest(target=target), patch.object(self.trace, "policy", lambda a: change(policy, read_policy(a))),
                  patch.object(self.trace, "probe", lambda a: change(launch, read_launch(a))),
                  self.assertRaisesRegex(TargetError, f"^pre_egress_{reason}$")):
                self.verify()

    def test_rejects_invalid_pins_and_reservation_collisions(self):
        colliding = replace(FIRST.target, shape=RETAINED.target.shape)
        for args, reason in (
            ({"retained": replace(RETAINED, target=colliding)}, "reservation_collision"),
            ({"retained": replace(RETAINED, postgres=FIRST.postgres)}, "reservation_collision"),
            ({"retained": FIRST}, "invalid_reservation"), ({"digest": "latest"}, "invalid_digest_pin"),
            *[({"retained": replace(RETAINED, postgres=Endpoint("tcp", address, port))}, "invalid_reservation")
              for address, port in (("169.254.169.254", 80), ("127.0.0.1", 8080), ("127.0.0.1", 8081),
                                    ("100.100.100.200", 80), ("fd00:ec2::254", 80), ("::102:304", 5432), ("2001::2", 5432),
                                    ("64:ff9b::a29f:87e8", 5432), ("64:ff9b:1::5", 5432), ("2002:c000:201::", 5432))],
        ):
            self.assertRaisesRegex(TargetError, f"^pre_egress_{reason}$", self.verify, **args)

    def test_rejects_wrong_effective_settings_and_digest(self):
        for field, scheme in (("gateway_url", "ws"), ("api_base", "http")):
            for value in (None, f"{scheme}://localhost:8081", f"{scheme}://127.0.0.1:8081/"):
                self.rejects("wrong_process_settings", path=KEEPALIVE,
                             launch=lambda r: replace(r, process=replace(r.process, **{field: value})))
        self.rejects("wrong_digest", path=KEEPALIVE,
                     launch=lambda r: replace(r, process=replace(r.process, digest="sha256:" + "b" * 64)))

    def test_rejects_unenforced_policy_and_broad_or_cross_reservation_rules(self):
        for fields, reason in (
            ({"default_deny": False}, "policy_not_enforced"),
            ({"enforced_at": 10}, "policy_not_enforced"),
            ({"namespace": "other"}, "policy_not_enforced"),
            ({"allowlist": (FIRST.postgres, RETAINED.postgres)}, "wrong_allowlist"),
            ({"allowlist": (replace(RETAINED.postgres, protocol="udp"),)}, "wrong_allowlist"),
            ({"allowlist": (replace(RETAINED.postgres, address="0.0.0.0/0"),)}, "wrong_allowlist"),
        ):
            self.rejects(reason, policy=lambda r: replace(r, policy=replace(r.policy, **fields)))
        self.rejects("wrong_allowlist", policy=lambda r: replace(
            r, policy=replace(r.policy, allowlist=(OTHER_POSTGRES[r.attempt.target],))))

    def test_requires_all_denials_zero_public_traffic_and_exact_postgres(self):
        for fields, reason in (
            *[({"denied": DENIED - {vector}}, "denial_unconfirmed") for vector in sorted(DENIED)],
            ({"generation": 99}, "denial_unconfirmed"),
            ({"namespace": "other"}, "denial_unconfirmed"),
        ):
            self.rejects(reason, launch=lambda r: replace(r, egress=replace(r.egress, **fields)))
        self.rejects("postgres_unconfirmed", launch=lambda r: replace(
            r, egress=replace(r.egress, postgres_allowed=OTHER_POSTGRES[r.attempt.target])))
        self.rejects("public_traffic_unconfirmed", launch=lambda r: replace(r, public_discord_packets=1))
