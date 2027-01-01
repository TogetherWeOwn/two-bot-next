import dataclasses
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_rollout as base
import worker_container_rollback as rollback
from staging_cloudflare_fixture import CloudflareFake, LAG_COUNTERS

ACCOUNT = "a" * 32
WORKER = "two-bot-next-staging"
APPLICATION = "two-bot-next-twobotcontainer-staging"
APP_ID = "app-1"
NAMESPACE = "ns-1"
GOOD_VERSION = "11111111-1111-4111-8111-111111111111"
BAD_VERSION = "22222222-2222-4222-8222-222222222222"
SHA = "0123456789abcdef0123456789abcdef01234567"
IMAGE_AT = "registry.cloudflare.com/acct/two-bot-next-twobotcontainer-staging@sha256:"


def good_image():
    return IMAGE_AT + "a" * 64


def bad_image():
    return IMAGE_AT + "b" * 64


def components(gateway="ready"):
    return [["process", "ready"], ["gateway", gateway], ["database", "ready"],
            ["token_invalid", "ready"]]


def rollout_row(rollout_id, image, created="2026-10-15T00:00:00Z", status="completed",
                target_version=7, steps=None, progress=None):
    return {"id": rollout_id, "created_at": created, "status": status,
            "strategy": "rolling", "kind": "full_auto", "target_version": target_version,
            "current_version": target_version - 1,
            "target_configuration": {"image": image, "instance_type": "lite"},
            "current_configuration": {"image": image},
            "health": {"instances": {"active": 1, "healthy": 1, "failed": 0,
                                     "starting": 0, "scheduling": 0}},
            "progress": {"total_steps": 1, "current_step": 1, "total_instances": 1,
                         "updated_instances": 1} if progress is None else progress,
            "steps": [{"status": "completed"}] if steps is None else steps}


def unconverged_row(rollout_id, image, **overrides):
    overrides.setdefault("status", "replaced")
    overrides.setdefault("steps", [{"status": "in_progress"}])
    overrides.setdefault("progress", {"total_steps": 1, "current_step": 1,
                                      "total_instances": 1, "updated_instances": 0})
    return rollout_row(rollout_id, image, **overrides)


class FakeClient(rollback.RollbackClient):
    def __init__(self, routes):
        super().__init__(ACCOUNT, "token")
        self.routes = routes
        self.calls = []

    def api(self, path):
        self.calls.append(("GET", path))
        data = self.routes[("GET", path)]()
        base.require(base.mapping(data).get("success") is True and "result" in data,
                     "api_failure")
        return data["result"]

    def post(self, path, body):
        self.calls.append(("POST", path, body))
        return self.routes[("POST", path)](body)

    def request(self, url, authenticated=False):
        self.calls.append(("PROBE", url))
        return self.routes[("PROBE", url.rsplit("/", 1)[-1])]()


def ready_probe(version, revision=SHA, gateway="ready", health=200, status=200):
    def handler():
        body = json.dumps({"components": components(gateway), "jobs": {},
                           "build_revision": revision, "build_id": "1-1"}).encode()
        return status, {"x-two-worker-version": version}, body
    def health_handler():
        return health, {}, b"{}"

    return handler, health_handler


def control_stub(epoch=9):
    calls = []
    phase = {"current": "active"}

    def control(action, epoch_arg=None, expected_deployment=None):
        calls.append((action, epoch_arg, expected_deployment))
        if action == "status":
            return {"owner": {"phase": phase["current"], "epoch": epoch}, "running": True}
        if action == "fence":
            phase["current"] = "fenced"
        else:
            phase["current"] = "active"
        return {"owner": {"phase": phase["current"], "epoch": epoch + 1,
                          "deploymentId": expected_deployment},
                "deploymentId": expected_deployment}
    return control, calls


class Clock:
    def __init__(self):
        self.t = 0.0

    def now(self):
        return self.t

    def sleep(self, seconds):
        self.t += seconds


def make_rollback(routes, variant="staging", control=None, now=None, sleep=None,
                  expected_sha=SHA, clock=None):
    control = control or control_stub()[0]
    log = io.StringIO()
    routes = dict(routes)
    routes.setdefault(("GET", f"/workers/scripts/{WORKER}/versions/{GOOD_VERSION}"), version_route())
    client = FakeClient(routes)
    clock = clock or Clock()
    rb = rollback.Rollback(
        client, control, "https://two-bot-next-staging.workers.dev", variant,
        WORKER, APPLICATION, APP_ID, expected_sha, "700",
        now=now or clock.now, sleep=sleep or clock.sleep,
        log=lambda msg: log.write(msg + "\n"), staging_use=lambda action: None,
        actor="rollback-700")
    return rb, client, log


def version_route(version=GOOD_VERSION, message=SHA):
    result = {"id": version, "resources": {"bindings": [
        {"name": "STAGING_RUNTIME_POLICY", "type": "plain_text", "text": "bounded"},
        {"name": "TWO_DEPLOY_ENV", "type": "plain_text", "text": "staging"},
        {"name": "CONTAINER_RELEASE", "type": "plain_text", "text": message},
    ]}}
    if message is not None:
        result["annotations"] = {"workers/message": message}
    return lambda: {"success": True, "result": result}


class StagingRestorePolicyTests(unittest.TestCase):
    def test_policy_requires_exact_immutable_bindings_and_identity(self):
        path = f"/workers/scripts/{WORKER}/versions/{GOOD_VERSION}"
        valid = version_route()()["result"]
        client = FakeClient({("GET", path): version_route()})
        rollback.validate_staging_restore_policy(client, WORKER, GOOD_VERSION, SHA)
        self.assertEqual(client.calls, [("GET", path)])
        cases = [dict(valid, id=BAD_VERSION), dict(valid, resources={})]
        for name in ("STAGING_RUNTIME_POLICY", "TWO_DEPLOY_ENV", "CONTAINER_RELEASE"):
            bindings = valid["resources"]["bindings"]
            row = next(row for row in bindings if row["name"] == name)
            for altered in ([], [row, row], [dict(row, text="wrong")],
                            [dict(row, type="secret_text")]):
                cases.append(dict(valid, resources={"bindings": [
                    item for item in bindings if item["name"] != name] + altered}))
        for value in cases:
            with self.subTest(value=value):
                client = FakeClient({("GET", path): lambda: {"success": True, "result": value}})
                with self.assertRaises(rollback.GateError):
                    rollback.validate_staging_restore_policy(client, WORKER, GOOD_VERSION, SHA)
                self.assertEqual(client.calls, [("GET", path)])
        for sha in (None, "unknown", "f" * 40):
            with self.subTest(sha=sha), self.assertRaises(rollback.GateError):
                rollback.validate_staging_restore_policy(
                    FakeClient({("GET", path): version_route()}), WORKER, GOOD_VERSION, sha)

    def test_missing_or_malformed_policy_resources_are_unproved(self):
        path = f"/workers/scripts/{WORKER}/versions/{GOOD_VERSION}"
        cases = [{"id": GOOD_VERSION}]
        for resources in (None, [], "must-not-echo", {}, {"bindings": None},
                          {"bindings": {}}, {"bindings": "must-not-echo"}):
            cases.append({"id": GOOD_VERSION, "resources": resources})
        for value in cases:
            with self.subTest(value=value):
                client = FakeClient({("GET", path): lambda: {"success": True, "result": value}})
                with self.assertRaisesRegex(rollback.GateError,
                                            "^staging_restore_policy_unproved$"):
                    rollback.validate_staging_restore_policy(client, WORKER, GOOD_VERSION, SHA)
                self.assertEqual(client.calls, [("GET", path)])

    def test_adapter_preserves_window_and_excludes_ambient_credentials_and_outputs(self):
        env = {"PATH": "/usr/bin", "GITHUB_RUN_ID": "700", "GITHUB_RUN_ATTEMPT": "2",
               "STAGING_USE_EXPIRES_AT": "1700001000000", "GITHUB_OUTPUT": "must-not-write",
               "CLOUDFLARE_API_TOKEN": "must-not-forward", "STAGING_USE_MINUTES": "360"}
        use = rollback.staging_restore_client(
            env, "https://two-bot-next-staging.acct.workers.dev", "t" * 32,
            GOOD_VERSION, SHA, "receipt.jsonl")
        with mock.patch.object(rollback.subprocess, "run", return_value=mock.Mock(returncode=0)) as run:
            for action in ("restore-check", "rebind"):
                use(action)
                args, kwargs = run.call_args
                self.assertEqual(args[0][-1], action)
                self.assertEqual(kwargs["env"]["STAGING_USE_EXPIRES_AT"], env["STAGING_USE_EXPIRES_AT"])
                self.assertEqual(kwargs["env"]["GITHUB_RUN_ATTEMPT"], "2")
                self.assertEqual(kwargs["env"]["STAGING_USE_SHA"], SHA)
                self.assertEqual(kwargs["env"]["STAGING_USE_DEPLOYMENT"], GOOD_VERSION)
                self.assertEqual(set(kwargs["env"]), {
                    "PATH", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "STAGING_USE_EXPIRES_AT",
                    "STAGING_WORKER_URL", "OWNERSHIP_CONTROL_TOKEN", "STAGING_USE_DEPLOYMENT",
                    "STAGING_USE_SHA", "STAGING_USE_RECEIPT"})
                self.assertEqual(kwargs["timeout"], rollback.CONTROL_TIMEOUT_SECONDS)
            run.return_value.returncode = 1
            with self.assertRaisesRegex(rollback.GateError, "staging_restore_control_failed"):
                use("rebind")
            with self.assertRaisesRegex(rollback.GateError, "staging_restore_action_invalid"):
                use("begin")
        for key in ("GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "STAGING_USE_EXPIRES_AT"):
            for bad in ("", "0", "-1", "1e3", "secret\n", None):
                with self.subTest(key=key, bad=bad), self.assertRaises(rollback.GateError):
                    rollback.staging_restore_client(dict(env, **{key: bad}), "url", "token",
                                                    GOOD_VERSION, SHA, "receipt.jsonl")


class SnapshotTests(unittest.TestCase):
    def test_snapshot_records_allowlisted_serving_state(self):
        prev = rollout_row("r-prev", good_image(), created="2026-10-14T00:00:00Z")
        routes = {
            ("GET", "/containers/applications"): lambda: {
                "success": True, "result": [{"id": APP_ID, "name": APPLICATION,
                                             "durable_objects": {"namespace_id": NAMESPACE}}]},
            ("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100"): lambda: {
                "success": True, "result": [prev]},
            ("GET", f"/workers/scripts/{WORKER}/deployments"): lambda: {
                "success": True, "result": {"deployments": [
                    {"versions": [{"version_id": GOOD_VERSION, "percentage": 100}]}]}},
            ("GET", f"/workers/scripts/{WORKER}/versions/{GOOD_VERSION}"): version_route(),
        }
        state = rollback.snapshot_state(FakeClient(routes), WORKER, APPLICATION)
        self.assertEqual(state, {"has_previous": True, "worker": WORKER,
                                 "application": APPLICATION, "application_id": APP_ID,
                                 "namespace_id": NAMESPACE, "serving_version": GOOD_VERSION,
                                 "serving_sha": SHA, "provenance_complete": True,
                                 "serving_rollout_id": "r-prev", "serving_image": good_image(),
                                 "recorded_at": state["recorded_at"]})
        self.assertNotIn("target_configuration", json.dumps(state))

    def test_snapshot_of_pre_stamp_version_records_no_sha(self):
        for message in (None, "deploy from dashboard", "0123abc"):
            with self.subTest(message=message):
                prev = rollout_row("r-prev", good_image(), created="2026-10-14T00:00:00Z")
                routes = {
                    ("GET", "/containers/applications"): lambda: {
                        "success": True, "result": [{"id": APP_ID, "name": APPLICATION,
                                                     "durable_objects": {"namespace_id": NAMESPACE}}]},
                    ("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100"): lambda: {
                        "success": True, "result": [prev]},
                    ("GET", f"/workers/scripts/{WORKER}/deployments"): lambda: {
                        "success": True, "result": {"deployments": [
                            {"versions": [{"version_id": GOOD_VERSION, "percentage": 100}]}]}},
                    ("GET", f"/workers/scripts/{WORKER}/versions/{GOOD_VERSION}"):
                        version_route(message=message),
                }
                state = rollback.snapshot_state(FakeClient(routes), WORKER, APPLICATION)
                self.assertTrue(state["has_previous"])
                self.assertIsNone(state["serving_sha"])
                self.assertFalse(state["provenance_complete"])

    def test_version_sha_refuses_identity_drift(self):
        routes = {("GET", f"/workers/scripts/{WORKER}/versions/{GOOD_VERSION}"):
                  version_route(version=BAD_VERSION)}
        with self.assertRaises(base.GateError) as raised:
            rollback.version_sha(FakeClient(routes), WORKER, GOOD_VERSION)
        self.assertEqual(str(raised.exception), "version_identity_drift")

    def test_split_traffic_has_no_previous(self):
        routes = {
            ("GET", "/containers/applications"): lambda: {
                "success": True, "result": [{"id": APP_ID, "name": APPLICATION,
                                             "durable_objects": {"namespace_id": NAMESPACE}}]},
            ("GET", f"/workers/scripts/{WORKER}/deployments"): lambda: {
                "success": True, "result": {"deployments": [
                    {"versions": [{"version_id": GOOD_VERSION, "percentage": 50},
                                  {"version_id": BAD_VERSION, "percentage": 50}]}]}},
        }
        state = rollback.snapshot_state(FakeClient(routes), WORKER, APPLICATION)
        self.assertEqual(state["has_previous"], False)

    def test_first_deploy_records_no_previous_instead_of_failing(self):
        routes = {
            ("GET", "/containers/applications"): lambda: {
                "success": True, "result": [{"id": APP_ID, "name": APPLICATION,
                                             "durable_objects": {"namespace_id": NAMESPACE}}]},
            ("GET", f"/workers/scripts/{WORKER}/deployments"): lambda: {
                "success": True, "result": {"deployments": []}},
        }
        state = rollback.build_snapshot(FakeClient(routes), WORKER, APPLICATION)
        self.assertEqual(state["has_previous"], False)

    def test_api_failure_still_fails_closed(self):
        routes = {("GET", "/containers/applications"): lambda: {"success": False}}
        with self.assertRaises(base.GateError):
            rollback.build_snapshot(FakeClient(routes), WORKER, APPLICATION)

    def test_ambiguous_application_fails_closed(self):
        routes = {("GET", "/containers/applications"): lambda: {
            "success": True, "result": []}}
        with self.assertRaises(base.GateError):
            rollback.snapshot_state(FakeClient(routes), WORKER, APPLICATION)


class TargetImageTests(unittest.TestCase):
    def test_accepts_digest_pinned_image_for_the_application(self):
        self.assertEqual(rollback.restore_image_shape(good_image(), APPLICATION),
                         good_image())

    def test_rejects_anything_else(self):
        for bad in ("latest", good_image().replace("@sha256:", ":latest@sha256:"),
                    IMAGE_AT + "z" * 64,
                    good_image().replace(APPLICATION, "other-app"),
                    good_image()[: len(good_image()) - 1],
                    None, 42):
            with self.subTest(bad=str(bad)[:40]):
                with self.assertRaises(base.GateError):
                    rollback.restore_image_shape(bad, APPLICATION)

    def test_rollout_image_validates_per_application(self):
        row = rollout_row("r-1", good_image())
        self.assertEqual(rollback.rollout_image(row, APPLICATION), good_image())
        with self.assertRaises(base.GateError):
            rollback.rollout_image(row, "other-app")
        with self.assertRaises(base.GateError):
            rollback.rollout_image({"target_configuration": {}}, APPLICATION)


class GatewayStateTests(unittest.TestCase):
    def test_gateway_states(self):
        self.assertEqual(rollback.gateway_state({"components": components("ready")}), "ready")
        self.assertEqual(rollback.gateway_state({"components": components("down")}), "down")
        self.assertEqual(rollback.gateway_state({"components": components("bogus")}), "unready")
        self.assertEqual(rollback.gateway_state({"components": []}), "absent")
        self.assertEqual(rollback.gateway_state({}), "absent")
        self.assertEqual(rollback.gateway_state(None), "absent")


class GatePassTests(unittest.TestCase):
    def routes(self, **probe):
        handler, health = ready_probe(**probe)
        return {("PROBE", "readyz"): handler, ("PROBE", "health"): health}

    def test_fully_ready_passes(self):
        rb, _, _ = make_rollback(self.routes(version=BAD_VERSION))
        passed, observation = rb.gate_pass(BAD_VERSION)
        self.assertTrue(passed)
        self.assertIn("gateway=ready", observation)

    def test_parked_gateway_fails(self):
        for kwargs in ({"version": BAD_VERSION, "gateway": "down"},
                       {"version": BAD_VERSION, "gateway": "starting"},
                       {"version": BAD_VERSION, "status": 503},
                       {"version": BAD_VERSION, "health": 503},
                       {"version": GOOD_VERSION},
                       {"version": BAD_VERSION, "revision": "f" * 40}):
            with self.subTest(kwargs=kwargs):
                rb, _, _ = make_rollback(self.routes(**kwargs))
                passed, _ = rb.gate_pass(BAD_VERSION)
                self.assertFalse(passed)

    def test_pre_stamp_version_is_recorded_not_failed(self):
        def unstamped():
            body = json.dumps({"components": components(), "jobs": {},
                               "build_revision": "unknown",
                               "build_id": "unknown"}).encode()
            return 200, {"x-two-worker-version": BAD_VERSION}, body
        rb, _, _ = make_rollback({("PROBE", "readyz"): unstamped,
                                  ("PROBE", "health"): lambda: (200, {}, b"{}")})
        passed, _ = rb.gate_pass(BAD_VERSION)
        self.assertTrue(passed)
        self.assertTrue(rb.evidence.get("pre_stamp_recorded"))

    def test_snapshot_rollback_ignores_the_failed_build_revision(self):
        routes = self.routes(version=BAD_VERSION, revision="f" * 40)
        rb, _, _ = make_rollback(routes, expected_sha=None)
        passed, observation = rb.gate_pass(BAD_VERSION)
        self.assertTrue(passed, observation)
        self.assertIn("gateway=ready", observation)
        rb, _, _ = make_rollback(routes, expected_sha=SHA)
        passed, _ = rb.gate_pass(BAD_VERSION)
        self.assertFalse(passed)

    def test_hostile_body_never_reaches_observation(self):
        marker = "sg%s%s%d" % ("ni", "p", id(object()))
        body = json.dumps({"components": [["gateway", "ready\nextra " + marker]],
                           "build_revision": SHA, "build_id": "1-1"}).encode()

        def hostile():
            return 200, {"x-two-worker-version": BAD_VERSION}, body
        rb, _, log = make_rollback({("PROBE", "readyz"): hostile,
                                    ("PROBE", "health"): lambda: (200, {}, b"{}")})
        passed, observation = rb.gate_pass(BAD_VERSION)
        self.assertFalse(passed)
        self.assertNotIn(marker, observation + log.getvalue())


class StableGateTests(unittest.TestCase):
    def test_streak_resets_on_a_miss(self):
        answers = iter([True] * 5 + [False] + [True] * rollback.STABLE_PASSES)
        rb, _, log = make_rollback({})
        rb.gate_pass = lambda version: (next(answers), "readyz=200 gateway=ready")
        rb.wait_stable(BAD_VERSION, 0.0)
        polls = log.getvalue().count("gate poll")
        self.assertEqual(polls, 5 + 1 + rollback.STABLE_PASSES)
        self.assertEqual(rb.evidence["stable_polls"], polls)

    def test_deadline_fails_closed(self):
        rb, _, _ = make_rollback({}, now=lambda: 10 ** 9)
        rb.gate_pass = lambda version: (True, "readyz=200 gateway=ready")
        with self.assertRaises(base.GateError):
            rb.wait_stable(BAD_VERSION, 0.0)


class RollbackRunTests(unittest.TestCase):
    def test_staging_restores_only_inside_retained_window_then_rebinds_before_probes(self):
        routes, _ = self.routes()
        rb, client, _ = make_rollback(routes)
        events = []
        def use(action):
            if action == "restore-check":
                self.assertFalse(any(call[0] in ("POST", "PROBE") for call in client.calls))
            else:
                self.assertTrue(rb.evidence["takeover"])
                self.assertTrue(any(call[0] == "POST" for call in client.calls))
                self.assertFalse(any(call[0] == "PROBE" for call in client.calls))
            events.append(action)
        rb.staging_use = use
        evidence = rb.run(GOOD_VERSION, good_image())
        self.assertEqual(events, ["restore-check", "rebind"])
        self.assertEqual(evidence["staging_use"], "retained-window-rebound-ready")
        self.assertEqual(evidence["gate"], "stable-200-gateway-ready")

    def test_missing_or_refused_window_never_mutates_and_failed_rebind_never_probes(self):
        for failure in ("missing", "restore-check", "rebind"):
            routes, _ = self.routes()
            rb, client, _ = make_rollback(routes)
            events = []
            def use(action):
                events.append(action)
                if action == failure:
                    raise rollback.GateError("staging_restore_control_failed")
            rb.staging_use = None if failure == "missing" else use
            with self.subTest(failure=failure), self.assertRaises(rollback.GateError):
                rb.run(GOOD_VERSION, good_image())
            self.assertFalse(any(call[0] == "PROBE" for call in client.calls))
            if failure != "rebind":
                self.assertFalse(any(call[0] == "POST" for call in client.calls))
            self.assertNotIn("gate", rb.evidence)
            self.assertEqual(events, [] if failure == "missing" else
                             ["restore-check", "rebind"] if failure == "rebind" else ["restore-check"])

    def test_production_restore_never_calls_the_staging_contract(self):
        routes, _ = self.routes()
        rb, client, _ = make_rollback(routes, variant="production")
        rb.staging_use = mock.Mock(side_effect=AssertionError("production must not use staging"))
        rb.run(GOOD_VERSION, good_image())
        rb.staging_use.assert_not_called()
        self.assertNotIn("staging_use", rb.evidence)
        self.assertFalse(any("/versions/" in call[1] for call in client.calls))

    def test_stable_gate_budget_starts_after_restore_steps(self):
        clock = Clock()
        rb, _, _ = make_rollback(self.routes(serving=GOOD_VERSION)[0], clock=clock)
        restore = rb.restore_image

        def restore_image(image):
            clock.sleep(400)
            return restore(image)

        rb.restore_image = restore_image
        gate_started = []
        rb.take_over = lambda version: clock.sleep(500)
        rb.wait_stable = lambda version, started: gate_started.append(started)
        rb.run(GOOD_VERSION, good_image())
        self.assertEqual(gate_started, [900.0])

    def routes(self, serving=BAD_VERSION, *, stale_reads=0, listing_lag=False,
               counters=None, previous_probes=0):
        prev = rollout_row("r-prev", good_image(), created="2026-10-14T00:00:00Z")
        app = {"id": APP_ID, "name": APPLICATION,
               "durable_objects": {"namespace_id": NAMESPACE},
               "configuration": {"image": bad_image()}}
        history = [serving, GOOD_VERSION] if serving != GOOD_VERSION else [serving]
        cloudflare = CloudflareFake(history, app, [prev])

        def post_rollouts(body):
            row = rollout_row("r-new", body["target_configuration"]["image"],
                              created="2026-10-15T01:00:00Z", target_version=9)
            cloudflare.start_rollout(row, application_reads=None if listing_lag else 0,
                                     counters=counters, previous_probes=previous_probes)
            return {"id": row["id"], "target_version": row["target_version"]}

        def post_deployments(body):
            cloudflare.deploy_worker(body["versions"][0]["version_id"], deployment_reads=stale_reads)
            return {"ok": True}

        def readyz():
            image = cloudflare.ready_image()
            revision = SHA if image == good_image() else "f" * 40
            probe, _ = ready_probe(cloudflare.history[0], revision)
            return probe()

        def envelope(read):
            return lambda: {"success": True, "result": read()}

        routes = {
            ("GET", f"/workers/scripts/{WORKER}/deployments"): envelope(cloudflare.deployments),
            ("POST", f"/workers/scripts/{WORKER}/deployments"): post_deployments,
            ("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100"):
                envelope(cloudflare.rollout_listing),
            ("POST", f"/containers/applications/{APP_ID}/rollouts"): post_rollouts,
            ("GET", f"/containers/applications/{APP_ID}/rollouts/r-new"):
                envelope(lambda: cloudflare.rollout_detail("r-new")),
            ("GET", "/containers/applications"): envelope(cloudflare.application_listing),
            ("GET", f"/containers/applications/{APP_ID}"): envelope(
                lambda: {**app, "version": 9, "configuration": {"image": good_image()}}),
            ("PROBE", "readyz"): readyz,
            ("PROBE", "health"): ready_probe(GOOD_VERSION)[1],
        }
        return routes, cloudflare

    def test_full_restore_posts_worker_and_image_then_hands_over(self):
        routes, state = self.routes()
        control, calls = control_stub()
        rb, client, _ = make_rollback(routes, control=control)
        evidence = rb.run(GOOD_VERSION, good_image())
        posts = [call for call in client.calls if call[0] == "POST"]
        worker_post = next(body for method, path, body in posts if "deployments" in path)
        self.assertEqual(worker_post["versions"], [{"version_id": GOOD_VERSION,
                                                    "percentage": 100}])
        self.assertEqual(worker_post["code_update_strategy"], {"mode": "immediate"})
        self.assertNotIn("force", json.dumps(worker_post))
        image_post = next(body for method, path, body in posts if "rollouts" in path
                          and not path.endswith("deployments"))
        self.assertEqual(image_post["strategy"], "rolling")
        self.assertEqual(image_post["step_percentage"], 100)
        self.assertEqual(image_post["target_configuration"], {"image": good_image()})
        actions = [action for action, _, _ in calls]
        self.assertEqual(actions, ["status", "fence", "status", "deployment-takeover"])
        self.assertEqual(calls[-1][2], GOOD_VERSION)
        self.assertEqual(evidence["restored_version"], GOOD_VERSION)
        self.assertEqual(evidence["from_version"], BAD_VERSION)
        self.assertEqual(state.history[0], GOOD_VERSION)

    def test_production_waits_through_stale_worker_readback_before_image_restore(self):
        routes, _ = self.routes(stale_reads=2)
        rb, client, _ = make_rollback(routes, variant="production")
        evidence = rb.run(GOOD_VERSION, good_image())
        path = f"/workers/scripts/{WORKER}/deployments"
        rollout_path = f"/containers/applications/{APP_ID}/rollouts"
        calls = [call[:2] for call in client.calls]
        start = calls.index(("POST", path))
        end = calls.index(("GET", rollout_path + "?limit=100"))
        self.assertEqual(calls[start:end], [("POST", path), ("GET", path),
                                            ("GET", path), ("GET", path)])
        self.assertEqual(calls.count(("POST", path)), 1)
        self.assertEqual(evidence["restored_version"], GOOD_VERSION)
        self.assertEqual(evidence["gate"], "stable-200-gateway-ready")

    def test_production_restore_uses_application_detail_with_stale_list_configuration(self):
        routes, _ = self.routes(listing_lag=True)
        rb, client, _ = make_rollback(routes, variant="production")
        self.assertEqual(rb.restore_image(good_image()), ("r-new", 9))
        self.assertIn(("GET", f"/containers/applications/{APP_ID}"), [call[:2] for call in client.calls])

    def test_production_worker_restore_exhausts_readback_without_continuing(self):
        routes, _ = self.routes(stale_reads=100)
        clock = Clock()
        control, actions = control_stub()
        rb, client, log = make_rollback(routes, variant="production", clock=clock, control=control)
        with self.assertRaisesRegex(base.GateError, "^rollback_not_active$"):
            rb.run(GOOD_VERSION, good_image())
        path = f"/workers/scripts/{WORKER}/deployments"
        calls = [call[:2] for call in client.calls]
        start = calls.index(("POST", path))
        self.assertEqual(calls[start:], [("POST", path)] + [("GET", path)] * 7)
        self.assertEqual(clock.t, 60)
        self.assertEqual([action for action, _, _ in actions], ["status", "fence"])
        self.assertNotIn("worker restored", log.getvalue())
        self.assertNotIn("restored_version", rb.evidence)

    def test_worker_restore_does_not_retry_readback_errors(self):
        path = f"/workers/scripts/{WORKER}/deployments"
        for failure in ("api_http_failure", "split_traffic_deployment", "invalid_version_id"):
            with self.subTest(failure=failure):
                routes, _ = self.routes()
                result = routes[("GET", path)]

                def readback():
                    if failure == "api_http_failure":
                        raise base.GateError(failure)
                    payload = result()
                    active = payload["result"]["deployments"][0]["versions"][0]
                    active.update({"percentage": 50} if failure == "split_traffic_deployment"
                                  else {"version_id": "malformed"})
                    return payload

                reads = iter((result, readback))
                routes[("GET", path)] = lambda: next(reads)()
                rb, client, log = make_rollback(routes)
                with self.assertRaisesRegex(base.GateError, f"^{failure}$"):
                    rb.run(GOOD_VERSION, good_image())
                calls = [call[:2] for call in client.calls]
                self.assertEqual(calls[calls.index(("POST", path)):],
                                 [("POST", path), ("GET", path)])
                self.assertNotIn("worker restored", log.getvalue())

    def test_worker_leg_skipped_when_already_restored(self):
        routes, _ = self.routes(serving=GOOD_VERSION)
        control, calls = control_stub()
        rb, client, _ = make_rollback(routes, control=control)
        path = f"/containers/applications/{APP_ID}/rollouts"
        post = routes[("POST", path)]

        def post_while_fenced(body):
            self.assertEqual([action for action, _, _ in calls], ["status", "fence"])
            return post(body)

        client.routes[("POST", path)] = post_while_fenced
        rb.run(GOOD_VERSION, good_image())
        self.assertEqual([call[:2] for call in client.calls if call[0] == "POST"],
                         [("POST", path)])

    def test_staging_polls_both_legs_despite_stale_worker_readback(self):
        for drift in (False, True):
            with self.subTest(drift=drift):
                routes, _ = self.routes(stale_reads=rollback.WORKER_RESTORE_READS + int(drift))
                path = f"/containers/applications/{APP_ID}/rollouts"
                completed = routes[("GET", path + "/r-new")]
                reads = iter(("progressing", "completed"))

                def read_rollout():
                    response = completed()
                    response["result"]["status"] = next(reads, "completed")
                    return response

                routes[("GET", path + "/r-new")] = read_rollout
                control, actions = control_stub()
                rb, client, _ = make_rollback(routes, control=control)
                if drift:
                    with self.assertRaisesRegex(base.GateError, "^rollback_not_active$"):
                        rb.run(GOOD_VERSION, good_image())
                    self.assertEqual([action for action, _, _ in actions], ["status", "fence"])
                else:
                    evidence = rb.run(GOOD_VERSION, good_image())
                    self.assertEqual(evidence["restored_rollout_id"], "r-new")
                    self.assertEqual(evidence["gate"], "stable-200-gateway-ready")
                worker_path = f"/workers/scripts/{WORKER}/deployments"
                posts = [call for call in client.calls if call[0] == "POST"]
                self.assertEqual([call[1] for call in posts], [worker_path, path])
                self.assertNotIn("force", posts[0][2])
                self.assertEqual(posts[1][2]["target_configuration"], {"image": good_image()})
                rollout_read = ("GET", path + "/r-new")
                self.assertEqual(client.calls.count(rollout_read), 2 if drift else 4)
                settled = client.calls.index(rollout_read, client.calls.index(rollout_read) + 1)
                worker_reads = [("GET", worker_path)] * rollback.WORKER_RESTORE_READS
                image_reads = [rollout_read, ("GET", "/containers/applications"), ("GET", path + "?limit=100")]
                self.assertEqual([call for call in client.calls[settled + 1:] if call[0] == "GET"],
                                 worker_reads + ([] if drift else image_reads * 2))

    def test_staging_keeps_fence_when_pinned_image_drifts_during_worker_wait(self):
        worker = f"/workers/scripts/{WORKER}/deployments"
        rollouts = f"/containers/applications/{APP_ID}/rollouts"
        pinned = ("GET", rollouts + "/r-new")
        for changes, failure in (
            ({"status": "reverted"}, "rollout_replaced_or_reverted"),
            ({"status": "replaced"}, "rollout_replaced_or_reverted"),
            ({"status": "progressing"}, "image_rollout_not_converged"),
            ({"health": {"instances": {"active": 0, "healthy": 0, "failed": 1,
                                       "starting": 0, "scheduling": 0}}}, "image_rollout_not_converged"),
            ({"id": "r-other"}, "rollout_identity_drift"),
            ({"target_version": 10}, "rollout_identity_drift"),
            ({"target_configuration": {"image": bad_image()}}, "rollout_identity_drift"),
        ):
            with self.subTest(changes=changes):
                routes, _ = self.routes(stale_reads=2)
                read_rollout = routes[pinned]
                control, actions = control_stub()
                rb, client, _ = make_rollback(routes, control=control)

                def read_pinned():
                    response = read_rollout()
                    if pinned in client.calls[:-1]:
                        response["result"].update(changes)
                    return response
                rb.staging_use = mock.Mock()
                client.routes[pinned] = read_pinned
                with self.assertRaisesRegex(base.GateError, f"^{failure}$"):
                    rb.run(GOOD_VERSION, good_image())
                calls = [call[:2] for call in client.calls]
                self.assertEqual([call for call in calls if call[0] == "POST"],
                                 [("POST", worker), ("POST", rollouts)])
                self.assertEqual(calls[calls.index(pinned):],
                                 [pinned, ("GET", worker), ("GET", worker), pinned])
                self.assertEqual([action for action, _, _ in actions], ["status", "fence"])
                rb.staging_use.assert_called_once_with("restore-check")
                self.assertNotIn("restored_rollout_id", rb.evidence)

    def test_staging_refuses_success_when_image_drifts_during_stable_probes(self):
        path = f"/containers/applications/{APP_ID}/rollouts"
        for drift in ("reverted", "superseded", "listing"):
            with self.subTest(drift=drift):
                routes, _ = self.routes()
                rb, client, _ = make_rollback(routes)
                routes = client.routes
                probe = routes[("PROBE", "readyz")]

                def readyz():
                    if drift == "reverted":
                        routes[("GET", path + "/r-new")] = lambda: {
                            "success": True, "result": {"id": "r-new", "status": "reverted"}}
                    elif drift == "superseded":
                        routes[("GET", path + "?limit=100")] = lambda: {"success": True, "result": [
                            rollout_row("r-later", bad_image(), created="2026-10-15T02:00:00Z")]}
                    else:
                        listing = ("GET", "/containers/applications")
                        routes[listing] = self.routes(listing_lag=True)[0][listing]
                    return probe()

                routes[("PROBE", "readyz")] = readyz
                failure = "rollout_replaced_or_reverted" if drift == "reverted" else "application_image_drift"
                with self.assertRaisesRegex(base.GateError, f"^{failure}$"):
                    rb.run(GOOD_VERSION, good_image())
                self.assertNotIn("gate", rb.evidence)
                self.assertEqual(sum(call[0] == "POST" for call in client.calls), 2)

    def test_image_restore_accepts_the_steady_state_lag_shape(self):
        for active, healthy in LAG_COUNTERS:
            with self.subTest(active=active, healthy=healthy):
                routes, _ = self.routes(stale_reads=2, listing_lag=True,
                                        counters=(active, healthy), previous_probes=1)
                rb, client, log = make_rollback(routes)
                evidence = rb.run(GOOD_VERSION, good_image())
                self.assertEqual(evidence["restored_rollout_id"], "r-new")
                self.assertEqual(evidence["stable_polls"], rollback.STABLE_PASSES + 1)
                self.assertIn("readyz=200 identity=mismatch", log.getvalue())
                posts = [call for call in client.calls if call[0] == "POST"]
                self.assertTrue(any("rollouts" in path for _, path, _ in posts))

    def test_staging_refuses_previous_container_after_worker_and_rollout_converge(self):
        routes, _ = self.routes(stale_reads=2, counters=LAG_COUNTERS[1],
                                previous_probes=None)
        rb, _, log = make_rollback(routes)
        with self.assertRaisesRegex(base.GateError, "^gate_timeout$"):
            rb.run(GOOD_VERSION, good_image())
        self.assertIn("readyz=200 identity=mismatch", log.getvalue())
        self.assertEqual(rb.evidence["restored_rollout_id"], "r-new")
        self.assertNotIn("restored_version", rb.evidence)
        self.assertNotIn("gate", rb.evidence)

    def test_production_variant_fences_then_takes_over_with_epoch(self):
        routes, _ = self.routes()
        control, calls = control_stub()
        rb, _client, _ = make_rollback(routes, control=control, variant="production")
        rb.take_over(GOOD_VERSION)
        self.assertEqual([(action, epoch) for action, epoch, _ in calls],
                         [("status", None), ("fence", 9), ("status", None), ("takeover", 9)])
        self.assertEqual(calls[-1][2], GOOD_VERSION)

    ACTIVE = {"owner": {"phase": "active", "epoch": 9, "actor": "deploy",
                        "deploymentId": BAD_VERSION}, "running": True}
    FENCED = {"owner": {"phase": "fenced", "epoch": 10, "actor": "rollback-700",
                        "deploymentId": None}, "running": False}
    TAKEN = {"owner": {"phase": "active", "epoch": 11, "actor": "rollback-700",
                       "deploymentId": GOOD_VERSION}, "running": False}

    TIMEOUT = "Ownership control request timeout attempts=1 elapsed=15s"

    def fence_rollback(self, *after_fence, variant="production", error=TIMEOUT):
        routes, state = self.routes()
        clock = Clock()
        control = rollback.control_client(variant, "t" * 32, "https://w.example",
                                          "https://s.example", "rollback-700")
        replies = iter((self.ACTIVE, error, *after_fence))
        calls = []

        def run(command, **kwargs):
            calls.append(command[2:])
            if command[2] == "observe":
                self.assertLessEqual(kwargs["timeout"], 30 - clock.t)
            reply = next(replies)
            if command[2] == "observe" and reply == self.TIMEOUT:
                clock.t += min(15, kwargs["timeout"])
                if kwargs["timeout"] < 15:
                    raise rollback.subprocess.TimeoutExpired(command, kwargs["timeout"])
            if isinstance(reply, str):
                return rollback.subprocess.CompletedProcess(command, 1, "", reply)
            body = json.dumps({"deploymentId": state.history[0], **reply})
            return rollback.subprocess.CompletedProcess(command, 0, body, "")

        self.enterContext(mock.patch.object(rollback.subprocess, "run", side_effect=run))
        rb, client, _ = make_rollback(routes, control=control, variant=variant, clock=clock)
        return rb, client, clock, calls

    def test_production_restores_after_timed_out_fence_completed(self):
        rb, _, _, calls = self.fence_rollback(self.FENCED, self.FENCED, self.TAKEN)
        evidence = rb.run(GOOD_VERSION, good_image())
        self.assertEqual(evidence["restored_version"], GOOD_VERSION)
        self.assertEqual(calls, [["status"], ["fence", "9"], ["observe"], ["status"], ["takeover", "10"]])

    def test_production_takeover_waits_for_timed_out_fence_to_stop(self):
        for pending in (self.ACTIVE, dict(self.FENCED, running=True), self.TIMEOUT):
            with self.subTest(pending=pending):
                rb, _, clock, calls = self.fence_rollback(pending, self.FENCED, self.TAKEN)
                rb.take_over(GOOD_VERSION)
                self.assertGreater(clock.t, 0)
                self.assertEqual(calls, [["status"], ["fence", "9"], ["observe"],
                                         ["observe"], ["takeover", "10"]])

    def test_timed_out_fence_rejects_conflicts_and_unreadable_status(self):
        for reply in (
            dict(self.FENCED, owner=dict(self.FENCED["owner"], actor="someone-else")),
            dict(self.FENCED, owner=dict(self.FENCED["owner"], epoch=11)),
            dict(self.FENCED, owner=dict(self.FENCED["owner"], deploymentId=GOOD_VERSION)),
            dict(self.ACTIVE, owner=dict(self.ACTIVE["owner"], epoch=10), running=False),
            dict(self.FENCED, running=None),
            "Ownership control failed (HTTP 403)",
            "Ownership control invalid response",
        ):
            with self.subTest(reply=reply):
                rb, client, _, calls = self.fence_rollback(reply)
                with self.assertRaises(base.GateError):
                    rb.run(GOOD_VERSION, good_image())
                self.assertEqual(calls, [["status"], ["fence", "9"], ["observe"]])
                self.assertFalse(any(call[0] == "POST" for call in client.calls))

    def test_timed_out_fence_refuses_at_deadline_without_another_fence(self):
        for pending in (self.ACTIVE, dict(self.FENCED, running=True), self.TIMEOUT):
            with self.subTest(pending=pending):
                rb, client, clock, calls = self.fence_rollback(*([pending] * 30))
                with self.assertRaises(base.GateError):
                    rb.run(GOOD_VERSION, good_image())
                self.assertEqual(clock.t, 30)
                self.assertTrue(all(call == ["observe"] for call in calls[2:]))
                self.assertFalse(any(call[0] == "POST" for call in client.calls))

    def test_only_production_fence_timeouts_trigger_observation(self):
        for variant, error in (("production", "Ownership control failed (HTTP 504)"),
                               ("production", "Ownership control failed (HTTP 401)"),
                               ("production", "Ownership control request failed"),
                               ("staging", "Ownership control request timeout")):
            with self.subTest(variant=variant, error=error):
                rb, client, _, calls = self.fence_rollback(variant=variant, error=error)
                with self.assertRaises(base.GateError):
                    rb.run(GOOD_VERSION, good_image())
                self.assertEqual(calls, [["status"], ["fence", "9"]])
                self.assertFalse(any(call[0] == "POST" for call in client.calls))

    def test_fenced_owner_that_is_still_running_blocks_the_restore(self):
        for variant in ("production", "staging"):
            with self.subTest(variant=variant):
                routes, _ = self.routes()
                calls = []

                def control(action, epoch=None, expected_deployment=None):
                    calls.append(action)
                    return {"owner": {"phase": "fenced", "epoch": 9, "deploymentId": None},
                            "running": True}

                rb, client, _ = make_rollback(routes, control=control, variant=variant)
                with self.assertRaisesRegex(base.GateError, "^owner_stop_unconfirmed$"):
                    rb.run(GOOD_VERSION, good_image())
                self.assertEqual(calls, ["status"])
                self.assertEqual([call for call in client.calls if call[0] == "POST"], [])

    def test_fenced_owner_that_is_stopped_proceeds_without_a_second_fence(self):
        routes, _ = self.routes()
        calls = []

        def control(action, epoch=None, expected_deployment=None):
            calls.append(action)
            if action == "status":
                return {"owner": {"phase": "fenced", "epoch": 9, "deploymentId": None},
                        "running": False}
            return {"owner": {"phase": "active", "epoch": 10, "deploymentId": expected_deployment},
                    "deploymentId": expected_deployment}

        rb, _, _ = make_rollback(routes, control=control, variant="production")
        rb.take_over_fence_first()
        self.assertEqual(calls, ["status"])

    def test_failed_restore_leaves_fixed_vocabulary_only(self):
        routes, _ = self.routes()
        routes[("GET", f"/containers/applications/{APP_ID}/rollouts/r-new")] = \
            lambda: {"success": True, "result": dict(
                rollout_row("r-new", good_image(),
                            created="2026-10-15T01:00:00Z", target_version=9),
                status="replaced")}
        control, _ = control_stub()
        rb, _, log = make_rollback(routes, control=control)
        with self.assertRaises(base.GateError) as ctx:
            rb.run(GOOD_VERSION, good_image())
        self.assertEqual(str(ctx.exception), "rollout_replaced_or_reverted")
        self.assertNotIn("bearer", log.getvalue().lower())


class MainValidationTests(unittest.TestCase):
    def run_main(self, argv, environ):
        stdout = io.StringIO()
        with redirect_stdout(stdout):
            code = rollback.main(argv, environ=environ)
        return code, stdout.getvalue()

    def base_env(self, **extra):
        env = {"CLOUDFLARE_ACCOUNT_ID": ACCOUNT, "CLOUDFLARE_API_TOKEN": "token",
               "OWNERSHIP_CONTROL_TOKEN": "t" * 32, "GITHUB_RUN_ID": "700"}
        env.update(extra)
        return env

    def test_needs_exactly_one_restore_source(self):
        url = "https://two-bot-next-staging.acct.workers.dev"
        cases = [
            ["rollback", "--variant", "staging", "--worker-url", url,
             "--actor", "a:b", "--evidence", "e.json"],
            ["rollback", "--variant", "staging", "--worker-url", url,
             "--snapshot", "s.json", "--target-version", GOOD_VERSION,
             "--actor", "a:b", "--evidence", "e.json"],
        ]
        for argv in cases:
            with self.subTest(argv=argv[-3:]):
                code, out = self.run_main(argv, self.base_env())
                self.assertEqual(code, 1)
                self.assertIn("either --snapshot or --target-version with --target-image",
                              out)
        code, out = self.run_main(
            ["rollback", "--variant", "staging", "--worker-url", url,
             "--target-version", GOOD_VERSION,
             "--actor", "a:b", "--evidence", "e.json"], self.base_env())
        self.assertEqual(code, 1)
        self.assertIn("--target-version needs --target-image", out)

    def test_staging_rollback_rejects_other_application_before_client(self):
        url = "https://two-bot-next-staging.acct.workers.dev"
        for source in (["--snapshot", "s.json"],
                       ["--target-version", GOOD_VERSION, "--target-image", good_image()]):
            with self.subTest(source=source[0]):
                factory = mock.Mock()
                output = io.StringIO()
                with redirect_stdout(output):
                    code = rollback.main(
                        ["rollback", "--variant", "staging", "--worker-url", url,
                         "--application", "two-bot-next-twobotcontainer-production",
                         "--actor", "a:b", "--evidence", "e.json", *source],
                        environ=self.base_env(), client_factory=factory)
                self.assertEqual(code, 1)
                self.assertIn("staging_application_invalid", output.getvalue())
                factory.assert_not_called()

    def test_application_guard_preserves_staging_and_production_target_selection(self):
        cases = [("staging", []), ("staging", ["--application", APPLICATION]),
                 ("production", ["--application", "custom-production"])]
        for variant, override in cases:
            with self.subTest(variant=variant, override=override):
                factory = mock.Mock()
                output = io.StringIO()
                with redirect_stdout(output):
                    code = rollback.main(
                        ["rollback", "--variant", variant, "--worker-url", "invalid",
                         "--actor", "a:b", "--evidence", "e.json", *override],
                        environ=self.base_env(), client_factory=factory)
                self.assertEqual(code, 1)
                self.assertNotIn("staging_application_invalid", output.getvalue())
                factory.assert_called_once()

    def test_rejects_bad_identity_before_any_call(self):
        url = "https://two-bot-next-staging.acct.workers.dev"
        code, out = self.run_main(
            ["rollback", "--variant", "staging", "--worker-url", url,
             "--snapshot", "s.json", "--expected-sha", "zzz",
             "--actor", "a:b", "--evidence", "e.json"], self.base_env())
        self.assertEqual(code, 1)
        self.assertIn("invalid_expected_sha", out)


class ProvenanceReceiptTests(unittest.TestCase):
    def receipt(self, **overrides):
        fields = {"worker": WORKER, "application": APPLICATION,
                  "version": GOOD_VERSION, "sha": SHA, "image": good_image()}
        fields.update(overrides)
        return rollback.ProvenanceReceipt(**fields)

    def test_complete_tuple_builds_and_validates(self):
        receipt = self.receipt()
        receipt.validate(version=GOOD_VERSION, sha=SHA, image=good_image())

    def test_missing_or_malformed_members_refuse_construction(self):
        cases = [
            ({"worker": ""}, "provenance_worker_invalid"),
            ({"worker": None}, "provenance_worker_invalid"),
            ({"application": ""}, "provenance_application_invalid"),
            ({"version": None}, "provenance_version_invalid"),
            ({"version": "not-a-uuid"}, "provenance_version_invalid"),
            ({"sha": None}, "provenance_sha_invalid"),
            ({"sha": ""}, "provenance_sha_invalid"),
            ({"sha": SHA[:39]}, "provenance_sha_invalid"),
            ({"sha": SHA.upper()}, "provenance_sha_invalid"),
            ({"image": None}, "provenance_image_invalid"),
            ({"image": good_image().replace(APPLICATION, "other-app")},
             "provenance_image_invalid"),
            ({"image": good_image().replace("@sha256:", ":latest@sha256:")},
             "provenance_image_invalid"),
        ]
        for overrides, code in cases:
            with self.subTest(overrides=str(overrides)[:60]):
                with self.assertRaises(base.GateError) as raised:
                    self.receipt(**overrides)
                self.assertEqual(str(raised.exception), code)

    def test_mismatched_inputs_refuse_and_name_the_member(self):
        receipt = self.receipt()
        cases = [
            ({"version": BAD_VERSION, "sha": SHA, "image": good_image()}, "member=version"),
            ({"version": GOOD_VERSION, "sha": "f" * 40, "image": good_image()}, "member=sha"),
            ({"version": GOOD_VERSION, "sha": SHA, "image": bad_image()}, "member=image"),
            ({"version": GOOD_VERSION, "sha": None, "image": good_image()}, "member=sha"),
        ]
        for inputs, member in cases:
            with self.subTest(member=member):
                with self.assertRaises(base.GateError) as raised:
                    receipt.validate(**inputs)
                self.assertEqual(str(raised.exception), "provenance_mismatch")
                self.assertEqual(raised.exception.detail, member)

    def test_receipt_is_immutable(self):
        receipt = self.receipt()
        for member in ("worker", "application", "version", "sha", "image"):
            with self.subTest(member=member):
                with self.assertRaises(dataclasses.FrozenInstanceError):
                    setattr(receipt, member, "tampered")
        self.assertEqual(receipt.sha, SHA)


class MainProvenanceTests(unittest.TestCase):
    def test_ordinary_production_rollback_guards_before_restore_during_propagation(self):
        application = rollback.APPLICATIONS["production"]
        image = f"registry.cloudflare.com/{ACCOUNT}/{application}@sha256:" + "a" * 64
        serving_sha = "b" * 40
        with tempfile.TemporaryDirectory() as directory:
            snapshot = self.write_snapshot(directory, worker=rollback.WORKERS["production"],
                                           application=application, serving_image=image)
            argv = ["rollback", "--variant", "production", "--worker-url",
                    "https://two-bot-next-production.acct.workers.dev", "--snapshot", str(snapshot),
                    "--actor", "fixture-actor", "--evidence", str(Path(directory) / "evidence.json")]
            client = mock.Mock(api=mock.Mock(return_value=rollout_row("r-prev", image)))
            for phase, actor, target_tree, refusal in (
                ("active", "fixture-actor", b"", "production_rollback_requires_protected_inverse"),
                ("fenced", f"production-schema-release:123:{serving_sha}", b"0480_event_attendance.sql", "production_rollback_fence_reserved"),
                ("active", "fixture-actor", b"0480_event_attendance.sql", None),
            ):
                with (self.subTest(refusal=refusal),
                      mock.patch.object(rollback, "validate_receipt_against_live"),
                      mock.patch.object(rollback, "serving_version", return_value=BAD_VERSION),
                      mock.patch.object(rollback, "version_sha", return_value=serving_sha),
                      mock.patch.object(rollback, "application_by_name", return_value={"id": APP_ID}),
                      mock.patch.object(rollback.subprocess, "run", side_effect=lambda args, **_: mock.Mock(
                          stdout={serving_sha: b"0480_event_attendance.sql", SHA: target_tree}[args[4]],
                      )),
                      mock.patch.object(rollback, "control_client", return_value=mock.Mock(return_value={
                          "deploymentId": GOOD_VERSION, "owner": {"phase": phase, "actor": actor},
                      })),
                      mock.patch.object(rollback.Rollback, "run", return_value={}) as restore):
                    code, output = self.run_main(argv, client)
                    self.assertEqual(code, int(refusal is not None), output)
                    if refusal:
                        self.assertIn(refusal, output)
                        restore.assert_not_called()
                    else:
                        restore.assert_called_once_with(GOOD_VERSION, image)

    def test_production_snapshot_requires_its_own_sha_even_with_explicit_sha(self):
        with tempfile.TemporaryDirectory() as directory:
            snapshot = self.write_snapshot(directory, worker=rollback.WORKERS["production"],
                                           application=rollback.APPLICATIONS["production"], serving_sha=None)
            argv = ["rollback", "--variant", "production", "--worker-url",
                    "https://two-bot-next-production.acct.workers.dev", "--snapshot", str(snapshot),
                    "--expected-sha", SHA, "--actor", "fixture-actor",
                    "--evidence", str(Path(directory) / "evidence.json")]
            for extra in ([], ["--dry-run"]):
                with self.subTest(extra=extra):
                    client = mock.Mock()
                    client.api.side_effect = rollback.GateError("unexpected_provider_read")
                    code, output = self.run_main([*argv, *extra], client)
                    self.assertEqual(code, 1, output)
                    self.assertIn("production_rollback_source_unproved", output)
                    client.api.assert_not_called()

    def test_production_schema_guard_requires_an_inspectable_source(self):
        with self.assertRaisesRegex(rollback.GateError, "^production_rollback_source_unproved$"):
            rollback.source_has_attendance_schema(None)
        git_error = rollback.subprocess.CalledProcessError(128, "git")
        with (mock.patch.object(rollback.subprocess, "run", side_effect=git_error),
              self.assertRaisesRegex(rollback.GateError, "^production_rollback_source_unproved$")):
            rollback.source_has_attendance_schema(SHA)

    URL = "https://two-bot-next-staging.acct.workers.dev"

    def base_env(self):
        return {"CLOUDFLARE_ACCOUNT_ID": ACCOUNT, "CLOUDFLARE_API_TOKEN": "token",
                "OWNERSHIP_CONTROL_TOKEN": "t" * 32, "GITHUB_RUN_ID": "700"}

    def run_main(self, argv, client):
        stdout = io.StringIO()
        with redirect_stdout(stdout):
            code = rollback.main(argv, environ=self.base_env(),
                                 client_factory=lambda _a, _t: client)
        return code, stdout.getvalue()

    def manual_argv(self, *extra):
        return ["rollback", "--variant", "staging", "--worker-url", self.URL,
                "--target-version", GOOD_VERSION, "--target-image", good_image(),
                "--actor", "a:b", "--evidence", "e.json", *extra]

    def live_routes(self, message=SHA, history=(BAD_VERSION, GOOD_VERSION),
                    served_image=None):
        served_image = good_image() if served_image is None else served_image
        deployments = [{"versions": [{"version_id": v, "percentage": 100}]}
                       for v in history]
        return {
            ("GET", f"/workers/scripts/{WORKER}/versions/{GOOD_VERSION}"):
                version_route(message=message),
            ("GET", f"/workers/scripts/{WORKER}/deployments"): lambda: {
                "success": True, "result": {"deployments": deployments}},
            ("GET", "/containers/applications"): lambda: {
                "success": True, "result": [{"id": APP_ID, "name": APPLICATION,
                                             "durable_objects": {"namespace_id": NAMESPACE}}]},
            ("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100"): lambda: {
                "success": True, "result": [rollout_row("r-prev", served_image)]},
        }

    def assert_refused_before_posts(self, argv, routes, code_text):
        client = FakeClient(routes)
        code, out = self.run_main(argv, client)
        self.assertEqual(code, 1)
        self.assertIn(code_text, out)
        self.assertFalse([call for call in client.calls if call[0] == "POST"],
                         client.calls)

    def test_manual_rollback_needs_the_receipt_sha(self):
        self.assert_refused_before_posts(self.manual_argv(), self.live_routes(),
                                         "manual_rollback_needs_expected_sha")

    def test_manual_rollback_refuses_a_sha_the_version_was_not_built_from(self):
        argv = self.manual_argv("--expected-sha", "f" * 40)
        self.assert_refused_before_posts(argv, self.live_routes(), "provenance_mismatch")

    def test_manual_rollback_refuses_a_pre_stamp_version(self):
        argv = self.manual_argv("--expected-sha", SHA)
        self.assert_refused_before_posts(argv, self.live_routes(message=None),
                                         "provenance_mismatch")

    def test_manual_rollback_refuses_a_version_that_never_served(self):
        argv = self.manual_argv("--expected-sha", SHA)
        self.assert_refused_before_posts(
            argv, self.live_routes(history=(BAD_VERSION,)),
            "provenance_version_never_served")

    def test_manual_rollback_refuses_an_image_that_never_served(self):
        argv = self.manual_argv("--expected-sha", SHA)
        self.assert_refused_before_posts(
            argv, self.live_routes(served_image=bad_image()),
            "provenance_image_never_served")

    def test_manual_rollback_refuses_an_image_from_a_rollout_that_never_served(self):
        for status in ("failed", "reverted", "pending", "progressing"):
            with self.subTest(status=status):
                served = rollout_row("r-prev", good_image(), status=status)
                routes = self.live_routes()
                routes[("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100")] = \
                    lambda served=served: {"success": True, "result": [served]}
                argv = self.manual_argv("--expected-sha", SHA)
                self.assert_refused_before_posts(argv, routes,
                                                 "provenance_image_never_served")

    def test_complete_receipt_validates_against_live_state(self):
        receipt = rollback.ProvenanceReceipt(WORKER, APPLICATION, GOOD_VERSION,
                                             SHA, good_image())
        rollback.validate_receipt_against_live(FakeClient(self.live_routes()), receipt)

    def test_complete_receipt_validates_when_the_image_rollout_was_superseded(self):
        # Cloudflare flips a superseded rollout from completed to replaced,
        # so after any deploy the previous image lives only in a replaced
        # rollout. Served-before membership must accept it: the 10-20
        # production drill refused its snapshot image here and restored
        # nothing (provenance_image_never_served).
        receipt = rollback.ProvenanceReceipt(WORKER, APPLICATION, GOOD_VERSION,
                                             SHA, good_image())
        routes = self.live_routes()
        routes[("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100")] = \
            lambda: {"success": True, "result": [
                rollout_row("r-newer", bad_image(),
                            created="2026-10-15T01:00:00Z", status="completed"),
                rollout_row("r-prev", good_image(), status="replaced")]}
        rollback.validate_receipt_against_live(FakeClient(routes), receipt)

    def test_receipt_refuses_an_image_from_a_replaced_rollout_still_in_flight(self):
        # A rollout can be replaced before it finishes (superseded in
        # flight), so a replaced row proves the image served only with
        # convergence evidence: every step completed, every instance
        # updated. The in-flight shape refuses like a never-served image.
        receipt = rollback.ProvenanceReceipt(WORKER, APPLICATION, GOOD_VERSION,
                                             SHA, good_image())
        routes = self.live_routes()
        served = unconverged_row("r-prev", good_image())
        routes[("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100")] = \
            lambda served=served: {"success": True, "result": [served]}
        with self.assertRaises(rollback.GateError) as caught:
            rollback.validate_receipt_against_live(FakeClient(routes), receipt)
        self.assertEqual(str(caught.exception), "provenance_image_never_served")

    def test_receipt_refuses_a_replaced_rollout_without_convergence_evidence(self):
        shapes = {
            "no steps": {"steps": []},
            "step pending": {"steps": [{"status": "pending"}]},
            "step count mismatch": {
                "steps": [{"status": "completed"}],
                "progress": {"total_steps": 2, "current_step": 1,
                             "total_instances": 1, "updated_instances": 1}},
            "instances lagging": {
                "progress": {"total_steps": 1, "current_step": 1,
                             "total_instances": 2, "updated_instances": 1}},
            "no instances": {
                "progress": {"total_steps": 1, "current_step": 1,
                             "total_instances": 0, "updated_instances": 0}},
            "progress missing": {"progress": {}},
        }
        for name, shape in shapes.items():
            with self.subTest(name=name):
                receipt = rollback.ProvenanceReceipt(WORKER, APPLICATION, GOOD_VERSION,
                                                     SHA, good_image())
                routes = self.live_routes()
                served = rollout_row("r-prev", good_image(), status="replaced",
                                     **shape)
                routes[("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100")] = \
                    lambda served=served: {"success": True, "result": [served]}
                with self.assertRaises(rollback.GateError) as caught:
                    rollback.validate_receipt_against_live(FakeClient(routes), receipt)
                self.assertEqual(str(caught.exception),
                                 "provenance_image_never_served")

    def snapshot_argv(self, path, *extra):
        return ["rollback", "--variant", "staging", "--worker-url", self.URL,
                "--snapshot", str(path), "--actor", "a:b", "--evidence", "e.json",
                *extra]

    def write_snapshot(self, tmp, **overrides):
        state = {"has_previous": True, "worker": WORKER, "application": APPLICATION,
                 "application_id": APP_ID, "namespace_id": NAMESPACE,
                 "serving_version": GOOD_VERSION, "serving_sha": SHA,
                 "serving_rollout_id": "r-prev", "serving_image": good_image(), "recorded_at": 1.0}
        state.update(overrides)
        state.setdefault("provenance_complete", state["serving_sha"] is not None)
        path = Path(tmp) / "snapshot.json"
        path.write_text(json.dumps(state))
        return path

    def snapshot_routes(self, image=None):
        image = good_image() if image is None else image
        return {("GET", f"/containers/applications/{APP_ID}/rollouts/r-prev"):
                lambda: {"success": True, "result": rollout_row("r-prev", image)}}

    def test_snapshot_rollback_refuses_image_drift_since_the_snapshot(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = self.write_snapshot(tmp)
            self.assert_refused_before_posts(self.snapshot_argv(path),
                                             self.snapshot_routes(bad_image()),
                                             "provenance_mismatch")

    def test_snapshot_rollback_refuses_a_conflicting_expected_sha(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = self.write_snapshot(tmp)
            argv = self.snapshot_argv(path, "--expected-sha", "f" * 40)
            self.assert_refused_before_posts(argv, self.snapshot_routes(),
                                             "provenance_mismatch")

    def test_snapshot_rollback_refuses_a_malformed_recorded_sha(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = self.write_snapshot(tmp, serving_sha="zzz")
            self.assert_refused_before_posts(self.snapshot_argv(path),
                                             self.snapshot_routes(),
                                             "invalid_snapshot_sha")

    def test_snapshot_rollback_revalidates_the_receipt_against_live_state(self):
        routes = self.snapshot_routes()
        routes[("GET", f"/workers/scripts/{WORKER}/versions/{GOOD_VERSION}")] = \
            version_route(message="f" * 40)
        with tempfile.TemporaryDirectory() as tmp:
            path = self.write_snapshot(tmp)
            self.assert_refused_before_posts(self.snapshot_argv(path), routes,
                                             "provenance_mismatch")

    def snapshot_run_routes(self, revision):
        handler, health = ready_probe(GOOD_VERSION, revision=revision)
        created = {"n": 0}

        def post_rollouts(body):
            created["n"] += 1
            return {"id": "r-new", "target_version": 9}

        def get_rollout():
            return {"success": True, "result": rollout_row(
                "r-new", good_image(), created="2026-10-15T02:00:00Z",
                status="completed", target_version=9)}

        deployments = [{"versions": [{"version_id": v, "percentage": 100}]}
                       for v in (GOOD_VERSION, BAD_VERSION)]
        return {
            ("GET", f"/containers/applications/{APP_ID}/rollouts/r-prev"):
                lambda: {"success": True, "result": rollout_row("r-prev", good_image())},
            ("GET", f"/workers/scripts/{WORKER}/versions/{GOOD_VERSION}"):
                version_route(message=SHA),
            ("GET", f"/workers/scripts/{WORKER}/deployments"): lambda: {
                "success": True, "result": {"deployments": deployments}},
            ("GET", "/containers/applications"): lambda: {
                "success": True, "result": [{"id": APP_ID, "name": APPLICATION,
                                             "durable_objects": {"namespace_id": NAMESPACE},
                                             "configuration": {"image": good_image()}}]},
            ("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100"): lambda: {
                "success": True, "result": [rollout_row("r-prev", good_image())]},
            ("POST", f"/containers/applications/{APP_ID}/rollouts"): post_rollouts,
            ("GET", f"/containers/applications/{APP_ID}/rollouts/r-new"): get_rollout,
            ("PROBE", "readyz"): handler,
            ("PROBE", "health"): health,
        }

    def run_snapshot_main(self, tmp, revision, route_overrides=None):
        routes = self.snapshot_run_routes(revision)
        routes.update(route_overrides or {})
        client = FakeClient(routes)
        control, _ = control_stub()
        clock = Clock()
        captured = {}
        real_cls = rollback.Rollback

        def spy_factory(*args, **kwargs):
            kwargs["now"] = clock.now
            kwargs["sleep"] = clock.sleep
            instance = real_cls(*args, **kwargs)
            captured["expected_sha"] = instance.expected_sha
            return instance

        path = self.write_snapshot(tmp)
        evidence = str(Path(tmp) / "evidence.json")
        argv = ["rollback", "--variant", "staging", "--worker-url", self.URL,
                "--snapshot", str(path), "--actor", "a:b",
                "--evidence", evidence]
        stdout = io.StringIO()
        with (mock.patch.object(rollback, "Rollback", spy_factory),
              mock.patch.object(rollback, "control_client",
                                lambda *args, **kwargs: control),
              mock.patch.object(rollback, "staging_restore_client",
                                lambda *args, **kwargs: lambda action: None),
              redirect_stdout(stdout)):
            code = rollback.main(argv, environ=self.base_env(),
                                 client_factory=lambda _a, _t: client)
        return code, stdout.getvalue(), captured, client, evidence

    def test_snapshot_rollback_pins_the_gate_to_the_recorded_sha(self):
        with tempfile.TemporaryDirectory() as tmp:
            code, out, captured, client, evidence = self.run_snapshot_main(tmp, SHA)
            self.assertEqual(code, 0, out)
            self.assertEqual(captured.get("expected_sha"), SHA)
            record = json.loads(Path(evidence).read_text())
        self.assertEqual(record["provenance"], "validated")
        self.assertEqual(record["provenance_sha"], SHA)
        self.assertTrue([call for call in client.calls if call[0] == "POST"],
                        client.calls)

    def test_snapshot_rollback_restores_when_the_snapshot_rollout_was_superseded(self):
        overrides = {
            ("GET", f"/containers/applications/{APP_ID}/rollouts/r-prev"):
                lambda: {"success": True, "result": rollout_row(
                    "r-prev", good_image(), status="replaced")},
            ("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100"):
                lambda: {"success": True, "result": [
                    rollout_row("r-newer", bad_image(),
                                created="2026-10-15T01:00:00Z",
                                status="completed", target_version=8),
                    rollout_row("r-prev", good_image(), status="replaced")]},
        }
        with tempfile.TemporaryDirectory() as tmp:
            code, out, _, client, evidence = self.run_snapshot_main(
                tmp, SHA, overrides)
            self.assertEqual(code, 0, out)
            record = json.loads(Path(evidence).read_text())
        self.assertEqual(record["provenance"], "validated")
        self.assertEqual(record["restored_image_digest"], "sha256:" + "a" * 64)
        self.assertTrue([call for call in client.calls if call[0] == "POST"],
                        client.calls)

    def test_snapshot_rollback_refuses_when_the_snapshot_rollout_never_converged(self):
        row = unconverged_row("r-prev", good_image())
        overrides = {
            ("GET", f"/containers/applications/{APP_ID}/rollouts/r-prev"):
                lambda row=row: {"success": True, "result": row},
            ("GET", f"/containers/applications/{APP_ID}/rollouts?limit=100"):
                lambda row=row: {"success": True, "result": [row]},
        }
        with tempfile.TemporaryDirectory() as tmp:
            code, out, _, client, _ = self.run_snapshot_main(tmp, SHA, overrides)
            self.assertEqual(code, 1, out)
            self.assertIn("provenance_image_never_served", out)
        self.assertFalse([call for call in client.calls if call[0] == "POST"],
                         client.calls)

    def test_snapshot_rollback_gate_refuses_a_revision_other_than_the_receipt_sha(self):
        with tempfile.TemporaryDirectory() as tmp:
            code, out, captured, _, _ = self.run_snapshot_main(tmp, "f" * 40)
        self.assertEqual(code, 1)
        self.assertEqual(captured.get("expected_sha"), SHA)
        self.assertIn("gate_timeout", out)


class PostStatusTests(unittest.TestCase):
    class Response:
        def __init__(self, status, body):
            self.status, self.body = status, body

        def __enter__(self):
            return self

        def __exit__(self, *exc):
            return False

        def read(self, limit):
            return self.body[:limit]

    def client(self, status):
        body = json.dumps({"success": True, "result": {"id": "r-1"}}).encode()
        client = rollback.RollbackClient(ACCOUNT, "token")
        client.opener = type("Opener", (), {"open": lambda _self, request, timeout: self.Response(status, body)})()
        return client

    def test_created_201_is_success(self):
        self.assertEqual(self.client(201).post("/x", {}), {"id": "r-1"})

    def test_ok_200_is_success(self):
        self.assertEqual(self.client(200).post("/x", {}), {"id": "r-1"})

    def test_other_2xx_fails_closed(self):
        with self.assertRaises(base.GateError) as raised:
            self.client(202).post("/x", {})
        self.assertEqual(str(raised.exception), "api_http_failure")

    def test_deeply_nested_error_body_fails_closed_without_a_traceback(self):
        body = io.BytesIO(b"[" * (base.MAX_JSON_DEPTH + 1))
        error = base.HTTPError("https://api.invalid/x", 500, "boom", {}, body)

        def refuse(_self, request, timeout):
            raise error

        client = rollback.RollbackClient(ACCOUNT, "token")
        client.opener = type("Opener", (), {"open": refuse})()
        with self.assertRaises(base.GateError) as raised:
            client.post("/x", {})
        self.assertEqual(str(raised.exception), "api_http_failure")


class ControlFenceHintTests(unittest.TestCase):
    FENCED = ("Singleton is intentionally fenced or uninitialized; "
              "explicit staging release required\n")

    def refusal(self, stderr, variant="staging", action="takeover", epoch=None):
        failed = rollback.subprocess.CompletedProcess(args=[], returncode=1, stdout="", stderr=stderr)
        control = rollback.control_client(variant, "secret-token", "https://w.example",
                                          "https://s.example", "actor")
        with mock.patch.object(rollback.subprocess, "run", return_value=failed):
            with self.assertRaises(base.GateError) as raised:
                control(action, epoch)
        return raised.exception

    def test_fenced_refusal_carries_no_release_hint(self):
        error = self.refusal(self.FENCED)
        self.assertEqual(str(error), "ownership_control_failed")
        self.assertEqual(error.detail, "Singleton is intentionally fenced or uninitialized")
        self.assertNotIn("secret-token", error.detail)

    def test_production_fenced_refusal_names_no_staging_route(self):
        error = self.refusal(self.FENCED, variant="production", action="fence", epoch=9)
        self.assertEqual(str(error), "ownership_control_failed")
        self.assertNotIn("deploy-staging", error.detail)
        self.assertNotIn("release_fence", error.detail)

    def test_other_refusals_carry_no_release_hint(self):
        error = self.refusal("Ownership transition not confirmed\n")
        self.assertEqual(error.detail, "Ownership transition not confirmed")

    def test_transient_control_lines_reach_the_detail(self):
        cases = [
            ("Ownership control request timeout attempts=3 elapsed=45s; stop, do not change credentials\n",
             "Ownership control request timeout"),
            ("Ownership control request failed attempts=1 elapsed=2s; stop, do not change credentials\n",
             "Ownership control request failed"),
            ("Ownership control invalid response attempts=2 elapsed=12s; stop, do not change credentials\n",
             "Ownership control invalid response"),
        ]
        for stderr, prefix in cases:
            with self.subTest(prefix=prefix):
                error = self.refusal(stderr, variant="production", action="status")
                self.assertEqual(str(error), "ownership_control_failed")
                self.assertEqual(error.detail, prefix)
                self.assertNotIn("secret-token", error.detail)

    def test_fence_env_contract_that_makes_the_hint_dead(self):
        seen = {}

        def fake_run(command, **kwargs):
            seen[command[2]] = kwargs["env"]["OWNERSHIP_RELEASE_FENCE"]
            return rollback.subprocess.CompletedProcess(args=command, returncode=0,
                                                       stdout='{"ok": true}', stderr="")

        control = rollback.control_client("staging", "t" * 32, "https://w.example",
                                          "https://s.example", "actor")
        with mock.patch.object(rollback.subprocess, "run", side_effect=fake_run):
            control("deployment-takeover")
            control("takeover", 9)
            control("fence", 9)
            control("status")
        self.assertEqual(seen, {"deployment-takeover": "true", "takeover": "true",
                                "fence": "false", "status": "false"})


class ControlDeepStdoutTests(unittest.TestCase):
    # Depth-10000 nested objects exhaust the decoder recursion limit (the
    # probe suite's nested_object_body precedent). The hooked status parse
    # must map that to the fixed malformed-stdout refusal, not a traceback.
    DEEP_STATUS = '{"a":' * 10000 + "1" + "}" * 10000

    def control(self, stdout):
        control = rollback.control_client(
            "staging", "t" * 32, "https://w.example", "https://s.example", "actor")
        done = rollback.subprocess.CompletedProcess(
            args=[], returncode=0, stdout=stdout, stderr="")
        patcher = mock.patch.object(rollback.subprocess, "run", return_value=done)
        patcher.start()
        self.addCleanup(patcher.stop)
        return control

    def test_deeply_nested_status_refuses_as_invalid_response(self):
        with self.assertRaises(base.GateError) as caught:
            self.control(self.DEEP_STATUS)("status")
        self.assertEqual(str(caught.exception), "ownership_control_invalid_response")
        self.assertIsNone(caught.exception.detail)

    def test_deeply_nested_status_refuses_before_any_restore_post(self):
        routes = {("GET", f"/workers/scripts/{WORKER}/deployments"):
                  lambda: {"success": True, "result": {"deployments": [
                      {"versions": [{"version_id": BAD_VERSION,
                                     "percentage": 100}]}]}}}
        rb, client, _ = make_rollback(routes, control=self.control(self.DEEP_STATUS))
        with self.assertRaises(base.GateError) as caught:
            rb.run(GOOD_VERSION, good_image())
        self.assertEqual(str(caught.exception), "ownership_control_invalid_response")
        self.assertEqual([call for call in client.calls if call[0] == "POST"], [])


if __name__ == "__main__":
    unittest.main()
