"""Offline signed attendance acceptance with synthetic response envelopes."""

from copy import deepcopy
from datetime import timedelta
from email.message import Message
from http.client import HTTPResponse
from io import BytesIO, StringIO
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, call, patch
from urllib.error import HTTPError
from urllib.response import addinfourl

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import staging_attendance_acceptance as acceptance
from script_intake import decode_json

FIXTURE = decode_json(Path(__file__).with_name("fixtures").joinpath("staging_attendance_acceptance.json").read_bytes())
ROLLOUT, READY, RESULT, PLAN = (FIXTURE[key] for key in ("rollout", "ready", "result", "plan"))
IDENTITY = tuple(ROLLOUT[key] for key in ("worker_version", "revision", "build_id", "deploy_id"))
ORIGIN = acceptance.STAGING_ORIGIN
EVENT = RESULT["event_key"]
START = acceptance.fixture_start(PLAN["fixture_start"])

def plan_for_observation(observed):
    use = observed["lifecycle"]["use"]
    return {**PLAN, "lease": {field: use[field] for field in PLAN["lease"]}}

def signed_receipt(phase, plan):
    return {"schema": "two-bot-attendance-signed-probe.v1", "phase": phase, "event_key": plan["event_key"],
            "fixture_start": plan["fixture_start"], "lease": deepcopy(plan["lease"]),
            **{field: ROLLOUT[field] for field in ("worker_version", "revision", "build_id", "deploy_id")}}

def observed_at(moment):
    return moment.isoformat(timespec="milliseconds").replace("+00:00", "Z")

def active_observation():
    observed = deepcopy(FIXTURE["observed"])
    lifecycle = observed["lifecycle"]
    lifecycle["observedAt"] = observed_at(START + timedelta(minutes=10))
    lifecycle["use"].update(acquiredAt=int(START.timestamp()) * 1000,
                            expiresAt=int((START.timestamp() + 3600) * 1000))
    return observed

class AcceptanceTests(unittest.TestCase):
    def test_effective_configuration_and_cleanup(self):
        observed = active_observation()
        lifecycle, lease = observed["lifecycle"], observed["lifecycle"]["use"]

        def check(*args):
            with patch.object(acceptance.time, "time", return_value=START.timestamp() + 2700):
                return acceptance.validate_configuration(*args)

        self.assertEqual(check("finalized", ORIGIN, ROLLOUT, observed), IDENTITY)
        mismatches = {"guild_id": "2", "origin": "https://other.example.test", "build_id": "1234-2",
                      "attendance_read": 1, "attendance_capture": True, "signed_ingress": False, "foreign_fixture": "missing"}
        for field, bad in mismatches.items():
            with self.assertRaises((acceptance.Refused, acceptance.SmokeError)):
                check("finalized", ORIGIN, ROLLOUT, {**observed, field: bad})
        lease["expiresAt"] = 1
        with self.assertRaises(acceptance.Refused):
            check("finalized", ORIGIN, ROLLOUT, observed)
        observed.update(attendance_read=False, fixture_rows=0)
        lifecycle["running"] = False
        for action in ("stop", "release"):
            lifecycle["action"] = action
            with self.assertRaises(acceptance.Refused):
                check("cleanup", ORIGIN, ROLLOUT, observed)
        lease["phase"] = "released"
        self.assertEqual(check("cleanup", ORIGIN, ROLLOUT, observed), IDENTITY)
        with self.assertRaises(acceptance.Refused):
            check("cleanup", ORIGIN, ROLLOUT, {**observed, "fixture_rows": 1})

    def signed_peer(self, phase, *, wrong_result=False, drift=False, truncated_denial=False):
        requests, readies = [], []

        def check(request):
            if request.get_method() == "GET":
                self.assertEqual(request.full_url, ORIGIN + "/readyz")
                self.assertIsNone(request.get_header("X-two-signature"))
                readies.append(request)
                report = {**READY, "build_id": "1234-2"} if drift and requests else READY
                return 200, {"x-two-worker-version": ROLLOUT["worker_version"]}, report
            self.assertEqual(request.full_url, ORIGIN + "/internal/actions")
            key = decode_json(request.data)["event_key"]
            self.assertEqual(decode_json(request.data), {"action": "event.attendance.read", "event_key": key})
            self.assertIsNone(request.get_header("Idempotency-key"))
            self.assertRegex(request.get_header("X-two-signature"), r"^sha256=[a-f0-9]{64}$")
            self.assertRegex(request.get_header("X-two-nonce"), r"^[a-f0-9]{32}$")
            requests.append(key)
            headers = {"cache-control": "no-store"}
            envelope = {"request_id": request.get_header("X-request-id")}
            if phase == "finalized" and key == EVENT:
                result = {**RESULT, "final": 1} if wrong_result else RESULT
                return 200, headers, dict(envelope, ok=True, result=result)
            status, code = (403, "action_not_allowed") if phase == "off" else (404, "not_found")
            envelope.update(ok=False, error={"code": code, "message": "request refused", "retryable": False})
            body = json.dumps(envelope).encode("ascii")
            length = len(body) + int(truncated_denial)
            wire = (f"HTTP/1.1 {status} {code}\r\nContent-Type: application/json\r\n"
                    f"Cache-Control: no-store\r\nContent-Length: {length}\r\n\r\n").encode("ascii") + body
            response = HTTPResponse(Mock(makefile=Mock(return_value=BytesIO(wire))), method="POST")
            response.begin()
            with patch.object(acceptance, "no_redirect_opener") as opener:
                opener.return_value.open.side_effect = HTTPError(request.full_url, status, code, response.headers, response)
                return acceptance.send(request)

        return check, requests, readies

    def test_signed_denial_requires_a_complete_http_body(self):
        env = {"STAGING_ATTENDANCE_KEY_ID": "synthetic-key",
               "STAGING_ATTENDANCE_SIGNING_SECRET": "a" * 64}
        for phase, active, minutes in (("pending", True, 10), ("off", False, 47)):
            now = START + timedelta(minutes=minutes)
            observed = active_observation()
            observed.update(attendance_read=active, primary_fixture="pending" if active else "finalized")
            observed["lifecycle"]["observedAt"] = observed_at(now)
            plan = plan_for_observation(observed)
            args = [phase, "--rollout", "rollout", "--observed", "observed", "--plan", "plan", "--execute"]
            receipt = json.dumps(signed_receipt(phase, plan), sort_keys=True)
            for truncated in (False, True):
                with self.subTest(phase=phase, truncated=truncated):
                    check, requests, readies = self.signed_peer(phase, truncated_denial=truncated)
                    with (patch.object(acceptance, "read_object", side_effect=[plan, ROLLOUT, observed]),
                          patch.object(acceptance.time, "time", return_value=now.timestamp()),
                          patch.object(acceptance.time, "monotonic", return_value=0),
                          patch("sys.stdout", new_callable=StringIO) as stdout,
                          patch("sys.stderr", new_callable=StringIO) as stderr):
                        status = acceptance.main(args, env=env, check=check)
                    expected = (1, "", "FAIL: attendance acceptance input or transport refused\n") if truncated else (
                        0, f"{receipt}\nPASS: attendance {phase}\n", "")
                    self.assertEqual((status, stdout.getvalue(), stderr.getvalue()), expected)
                    self.assertEqual(requests, [EVENT])
                    self.assertEqual(len(readies), 1 if truncated else 2)

    def test_finalized_receipt_refuses_nested_duplicate_keys(self):
        observed = active_observation()
        now = int(START.timestamp()) + 3600
        observed["lifecycle"]["use"]["expiresAt"] = (now + 60) * 1000
        plan = plan_for_observation(observed)
        env = {"STAGING_ATTENDANCE_KEY_ID": "synthetic-key",
               "STAGING_ATTENDANCE_SIGNING_SECRET": "a" * 64}
        args = ["finalized", "--rollout", "rollout", "--observed", "observed",
                "--plan", "plan", "--execute"]

        def run(duplicate):
            calls = []

            def open_response(request, *, timeout):
                headers = Message()
                headers["content-type"] = "application/json"
                if request.get_method() == "GET":
                    self.assertEqual(request.full_url, ORIGIN + "/readyz")
                    calls.append("readyz")
                    headers["x-two-worker-version"] = ROLLOUT["worker_version"]
                    return addinfourl(BytesIO(json.dumps(READY).encode()), headers, request.full_url, 200)
                self.assertEqual(request.get_method(), "POST")
                self.assertEqual(request.full_url, ORIGIN + "/internal/actions")
                event_key = decode_json(request.data)["event_key"]
                calls.append(event_key)
                headers["cache-control"] = "no-store"
                envelope = {"request_id": request.get_header("X-request-id")}
                if event_key == EVENT:
                    envelope.update(ok=True, result=RESULT)
                    body = json.dumps(envelope).encode()
                    if duplicate:
                        # A last-wins decoder would still see the valid result.
                        body = body.replace(b'"starts_at":',
                                            b'"starts_at":"synthetic-private-response-text","starts_at":', 1)
                    return addinfourl(BytesIO(body), headers, request.full_url, 200)
                self.assertEqual(event_key, EVENT + ":foreign")
                envelope.update(ok=False, error={"code": "not_found", "message": "request refused", "retryable": False})
                raise HTTPError(request.full_url, 404, "not_found", headers, BytesIO(json.dumps(envelope).encode()))

            with (patch.object(acceptance, "no_redirect_opener") as opener,
                  patch.object(acceptance, "read_object", side_effect=[plan, ROLLOUT, observed]),
                  patch.object(acceptance.time, "time", return_value=now),
                  patch.object(acceptance.time, "monotonic", return_value=0),
                  patch("sys.stdout", new_callable=StringIO) as stdout,
                  patch("sys.stderr", new_callable=StringIO) as stderr):
                opener.return_value.open.side_effect = open_response
                status = acceptance.main(args, env=env)
            return status, stdout.getvalue(), stderr.getvalue(), calls

        receipt = json.dumps(signed_receipt("finalized", plan), sort_keys=True)
        self.assertEqual(run(duplicate=False), (0, f"{receipt}\nPASS: attendance finalized\n", "",
                                               ["readyz", EVENT, "readyz", EVENT + ":foreign", "readyz"]))
        self.assertEqual(run(duplicate=True),
                         (1, "", "FAIL: attendance acceptance input or transport refused\n", ["readyz", EVENT]))

    def test_finalized_probe_stops_when_serving_build_switches(self):
        args = ["finalized", "--rollout", "rollout", "--observed", "observed", "--plan", "plan", "--execute"]
        env = {"STAGING_ATTENDANCE_KEY_ID": "synthetic-key",
               "STAGING_ATTENDANCE_SIGNING_SECRET": "a" * 64}
        ready = ("GET", ORIGIN + "/readyz")
        signed = ("POST", ORIGIN + "/internal/actions")
        for drift in (False, True):
            with self.subTest(build_switch=drift):
                observed = active_observation()
                plan = plan_for_observation(observed)
                peer, keys, _ = self.signed_peer("finalized", drift=drift)
                check = Mock(side_effect=peer)
                with (patch.object(acceptance, "read_object", side_effect=[plan, ROLLOUT, observed]),
                      patch.object(acceptance.time, "time", return_value=START.timestamp() + 2760),
                      patch.object(acceptance.time, "monotonic", return_value=0),
                      patch("sys.stdout", new_callable=StringIO) as stdout,
                      patch("sys.stderr", new_callable=StringIO) as stderr):
                    status = acceptance.main(args, env=env, check=check)

                verdict = status, stdout.getvalue(), stderr.getvalue()
                requests = [entry.args[0] for entry in check.call_args_list]
                traffic = [(request.get_method(), request.full_url) for request in requests]
                if drift:
                    self.assertEqual(traffic, [ready, signed, ready])
                    self.assertEqual(keys, [EVENT])
                    self.assertEqual(verdict, (1, "", "FAIL: serving build did not match the staging rollout\n"))
                else:
                    receipt = json.dumps(signed_receipt("finalized", plan), sort_keys=True)
                    self.assertEqual(traffic, [ready, signed, ready, signed, ready])
                    self.assertEqual(keys, [EVENT, EVENT + ":foreign"])
                    self.assertEqual(verdict, (0, f"{receipt}\nPASS: attendance finalized\n", ""))

    @staticmethod
    def observations(plan, acquired):
        rows = {}
        for phase, minutes in zip(acceptance.PHASES, (10, 46, 47, 48)):
            row = deepcopy(FIXTURE["observed"])
            row.update(attendance_read=phase in ("pending", "finalized"),
                       primary_fixture="pending" if phase == "pending" else "finalized",
                       fixture_event_key=plan["event_key"])
            lifecycle = row["lifecycle"]
            lifecycle["observedAt"] = (acquired + timedelta(minutes=minutes)).isoformat(
                timespec="milliseconds").replace("+00:00", "Z")
            lifecycle["use"].update(plan["lease"])
            if phase == "cleanup":
                lifecycle.update(action="release", running=False)
                lifecycle["use"]["phase"] = "released"
                del row["primary_fixture"], row["foreign_fixture"]
                row["fixture_rows"] = 0
            else:
                row["signed_receipt"] = signed_receipt(phase, plan)
            rows[phase] = row
        return rows

    def offline(self, plan, rows, phase="rehearsal", extra=()):
        no_traffic = Mock(side_effect=AssertionError("unexpected staging request"))
        with (TemporaryDirectory() as directory,
              patch.object(acceptance, "credentials", side_effect=AssertionError("unexpected credentials")),
              patch.object(acceptance.time, "time", return_value=START.timestamp() + 86400)):
            rollout_path = Path(directory) / "rollout.json"
            observed_path = Path(directory) / "observed.json"
            plan_path = Path(directory) / "plan.json"
            rollout_path.write_text(json.dumps(ROLLOUT), encoding="utf-8")
            observed_path.write_text(json.dumps(rows), encoding="utf-8")
            plan_path.write_text(json.dumps(plan), encoding="utf-8")
            args = [phase, "--rollout", str(rollout_path), "--observed", str(observed_path),
                    "--plan", str(plan_path), *extra]
            with (patch("sys.stdout", new_callable=StringIO) as stdout,
                  patch("sys.stderr", new_callable=StringIO) as stderr):
                status = acceptance.main(args, env={}, check=no_traffic)
        no_traffic.assert_not_called()
        return status, stdout.getvalue(), stderr.getvalue()

    def test_rehearsal_refuses_an_earlier_signed_observation_on_the_same_rollout(self):
        previous_start = START - timedelta(hours=1)
        previous_plan = {**PLAN, "event_key": "attendance-acceptance:earlier",
                         "fixture_start": previous_start.strftime("%Y-%m-%dT%H:%M:%SZ"),
                         "lease": {**PLAN["lease"], "runId": "1234",
                                   "acquiredAt": PLAN["lease"]["acquiredAt"] - 3600000,
                                   "expiresAt": PLAN["lease"]["acquiredAt"]}}
        previous = self.observations(previous_plan, previous_start)
        current = self.observations(PLAN, START)
        passed = (0, "PASS: attendance rehearsal\n", "")
        mismatch = (1, "", "FAIL: signed attendance receipt did not match the rehearsal plan\n")
        self.assertEqual(self.offline(previous_plan, previous), passed)
        self.assertEqual(self.offline(PLAN, current), passed)
        for phase in ("pending", "finalized", "off"):
            with self.subTest(phase=phase):
                old_receipt = previous[phase]["signed_receipt"]
                self.assertEqual(self.offline(PLAN, {**current, phase: {
                    **current[phase], "signed_receipt": old_receipt,
                }}), mismatch)

        finalized = current["finalized"]["signed_receipt"]
        for field, value in (("event_key", previous_plan["event_key"]), ("fixture_start", previous_plan["fixture_start"]),
                             ("phase", "pending"), ("worker_version", "bbbbbbbb-cccc-dddd-eeee-ffffffffffff"),
                             ("lease", {**PLAN["lease"], "runId": "1234"}),
                             ("lease", {**PLAN["lease"], "runAttempt": 2}),
                             ("lease", {**PLAN["lease"], "runAttempt": True}),
                             ("lease", {**PLAN["lease"], "acquiredAt": PLAN["lease"]["acquiredAt"] - 1})):
            with self.subTest(field=field, value=value):
                changed = {**current["finalized"], "signed_receipt": {**finalized, field: value}}
                self.assertEqual(self.offline(PLAN, {**current, "finalized": changed}), mismatch)
        missing = {key: value for key, value in current["finalized"].items() if key != "signed_receipt"}
        self.assertEqual(self.offline(PLAN, {**current, "finalized": missing}), mismatch)

    def test_signature_matches_shared_wire_vectors(self):
        path = Path(__file__).resolve().parents[2] / "crates/core/tests/fixtures/internal-action-signing.json"
        for vector in decode_json(path.read_bytes())["vectors"]:
            headers = acceptance.signing_headers("fixture", vector["secret"].encode(), vector["timestamp"],
                                                 vector["nonce"], vector["body"].encode())
            self.assertEqual(headers["x-two-signature"], vector["signature"])

    def test_without_execute_sends_nothing(self):
        args = ["pending", "--rollout", "rollout", "--observed", "observed", "--plan", "plan"]
        with (patch.object(acceptance, "read_object", return_value=PLAN),
              patch.object(acceptance, "validate_configuration"), patch.object(acceptance, "validate_planned_fixture")):
            self.assertEqual(acceptance.main(args, env={}, check=lambda _: self.fail("network call")), 2)
            args[0] = "cleanup"
            self.assertEqual(acceptance.main([*args, "--execute"]), 1)
