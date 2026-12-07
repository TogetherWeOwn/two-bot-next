"""Offline synthetic-alert fixtures; stdlib only, no network access."""

import importlib
import io
import json
import os
import sys
import tempfile
import unittest
import urllib.error
import urllib.request
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

# Captured before any test patches urlopen, for the real-_get fixtures.
_REAL_URLOPEN = urllib.request.urlopen

sys.path.insert(0, str(Path(__file__).resolve().parent))
alert = importlib.import_module("synthetic_alert")
history = importlib.import_module("synthetic_alert_history")

EVIDENCE = {
    "origin": "https://two-bot-next-staging.example.workers.dev",
    "utc": "2026-10-16T00:00:00Z",
    "checks": [
        {"check": "health", "verdict": "pass", "shape": "health 200"},
        {"check": "readyz", "verdict": "fail", "shape": "readyz 503: parked"},
        {"check": "build", "verdict": "pass", "shape": "build_revision abc build_id 1"},
    ],
    "build_revision": "abc123",
    "build_id": "build-1",
    "result": "fail",
}

class SyntheticAlertTests(unittest.TestCase):
    def setUp(self):
        guard = mock.patch.object(urllib.request, "urlopen",
                                  side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        # Decide fixtures model a clean issue tracker; the reconcile read has
        # its own test below.
        self.reconcile = mock.patch.object(alert, "open_issue_without_incident", return_value=False)
        self.reconcile.start()
        self.addCleanup(mock.patch.stopall)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.evidence = str(self.dir / "evidence.json")
        Path(self.evidence).write_text(json.dumps(EVIDENCE))

    def base_env(self):
        return {"RUN_ID": "999", "GITHUB_RUN_ID": "999", "GITHUB_TOKEN": "test-token",
                "PROBE_OUTCOME": "failure", "FORCE_FAIL": "true",
                "GIT_SHA": "deadbeef",
                "GITHUB_SERVER_URL": "https://github.com",
                "GITHUB_REPOSITORY": "TogetherWeOwn/two-bot-next"}

    def test_alert_transition_retries_failed_delivery_and_recovers_once(self):
        self.assertIsNone(alert.transition("failure", []))
        self.assertEqual(alert.transition("failure", [("failure", "success")]), "alert")
        delivered = [("failure", "success"), ("failure", "success")]
        self.assertIsNone(alert.transition("failure", delivered))
        self.assertEqual(alert.transition("success", delivered), "recovery")
        self.assertIsNone(alert.transition("success", [("success", "success"), *delivered[:1]]))
        undelivered = [("failure", "failure"), ("failure", "success")]
        self.assertEqual(alert.transition("failure", undelivered), "alert")
        self.assertEqual(alert.transition("success", undelivered), "alert")
        self.assertEqual(alert.transition("failure", [], force_fail=True), "alert")
        recovery = alert.build_content("staging", EVIDENCE, "deadbeef", "link", "recovery")
        self.assertTrue(recovery.startswith("two-bot-next RECOVERY synthetic-user-flow:staging"))
        self.assertIn("healthy again", recovery)

    def test_history_error_on_green_keeps_incident_open(self):
        # A history-read error on the first green run after an incident must
        # not close the incident: decide returns no event (green stays green)
        # and the next green run with good history still owes the recovery.
        with mock.patch.object(alert, "previous_probe_outcomes",
                               side_effect=history.HistoryError("history unavailable")):
            self.assertIsNone(alert.decide_event({**self.base_env(), "PROBE_OUTCOME": "success",
                                                  "FORCE_FAIL": "false"}, "staging"))
        delivered = [("failure", "success"), ("failure", "success")]
        self.assertEqual(alert.transition("success", delivered), "recovery")

    def fake_history(self, samples, decide="success", job_conclusions=None):
        """Paginated fake for previous_probe_outcomes over chronological samples.

        Each job carries the conclusion a normally finished job would have
        ("failure" when the probe or decide step failed, else "success")
        unless `job_conclusions` overrides it per chronological index.
        """
        import re
        import urllib.parse

        class Fake:
            def __init__(self):
                self.samples = list(samples)
                self.jobs_calls = 0

            def __call__(self, path, _token):
                parsed = urllib.parse.urlparse(path)
                query = urllib.parse.parse_qs(parsed.query)
                if "/actions/workflows/" in parsed.path:
                    runs = [{"id": 10000 + i, "run_number": i + 1, "event": "schedule"}
                            for i in range(len(self.samples))]
                    runs.append({"id": 99999, "run_number": len(runs) + 1,
                                 "event": "schedule"})
                    newest = sorted(runs, key=lambda run: run["run_number"], reverse=True)
                    page = int(query.get("page", ["1"])[0])
                    per_page = min(int(query.get("per_page", ["30"])[0]), 100)
                    start = (page - 1) * per_page
                    return {"total_count": len(newest),
                            "workflow_runs": newest[start:start + per_page]}
                self.jobs_calls += 1
                index = int(re.search(r"/actions/runs/(\d+)/jobs", parsed.path).group(1)) - 10000
                probe, delivery = self.samples[index]
                steps = [{"name": history.PROBE_STEPS["staging"], "conclusion": probe}]
                if decide is not None:
                    steps.append({"name": history.DECIDE_STEPS["staging"],
                                  "conclusion": decide})
                steps.append({"name": history.ALERT_STEPS["staging"],
                              "conclusion": delivery})
                conclusion = (job_conclusions or {}).get(
                    index,
                    "failure" if probe == "failure" or decide == "failure"
                    else "success")
                return {"jobs": [{"name": history.JOB_NAMES["staging"],
                                  "conclusion": conclusion, "steps": steps}]}

            def env(self, current):
                return {"GITHUB_TOKEN": "test-token", "GITHUB_REPOSITORY": "owner/repo",
                        "GITHUB_RUN_ID": "99999", "PROBE_OUTCOME": current,
                        "FORCE_FAIL": "false"}

        return Fake()

    def serve_history(self, runs_body, jobs_body):
        """Serve runs/jobs JSON over loopback HTTP for the real _get."""
        import http.server
        import threading
        import urllib.parse

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                parsed = urllib.parse.urlparse(self.path)
                body = jobs_body if "/jobs" in parsed.path else runs_body(
                    urllib.parse.parse_qs(parsed.query))
                payload = body if isinstance(body, bytes) else json.dumps(body).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args):
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()

        def stop():
            server.shutdown()
            server.server_close()

        self.addCleanup(stop)
        return f"http://127.0.0.1:{server.server_port}"

    def test_missing_token_fails_closed_without_a_request(self):
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.dict(os.environ, {"PROBE_OUTCOME": "failure"}, clear=True), \
                redirect_stdout(out), redirect_stderr(err), \
                mock.patch.object(alert, "previous_probe_outcomes", return_value=[("failure", "success")]), \
                mock.patch.object(urllib.request, "build_opener") as opener:
            code = alert.main(["--env", "staging", "--evidence", self.evidence])
        self.assertEqual(code, 1)
        opener.assert_not_called()
        self.assertIn("incident sink context is missing", err.getvalue())

    def fake_github(self, open_issues=(), status=None):
        """An opener standing in for api.github.com; records every request."""
        calls = []

        class FakeResponse:
            def __init__(self, payload):
                self.payload = payload

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

            def read(self, _n):
                return json.dumps(self.payload).encode()

        def fake(request, timeout=None):
            body = json.loads(request.data.decode()) if request.data else None
            calls.append((request.get_method(), request.full_url, body))
            if status is not None:
                raise urllib.error.HTTPError(request.full_url, status, "bad", {}, None)
            if request.get_method() == "GET":
                return FakeResponse(list(open_issues))
            if request.full_url.endswith("/issues"):
                return FakeResponse({"number": 41})
            return FakeResponse({})

        opener = mock.Mock()
        opener.open.side_effect = fake
        return opener, calls

class MalformedHistoryAcceptanceTests(unittest.TestCase):
    """Protected, offline history-admission and decision contract.

    Check: python3 -m unittest discover -s scripts -p test_synthetic_alert.py -v
    Admission failures are HistoryError(code="history_unknown",
    next_action="inspect_workflow_history"); diagnostics never echo remote data.
    Optional --decide-only --json emits one bounded JSON object on stdout:
    schema_version=1, check_id=synthetic-user-flow:<env>, run_id=<current run>,
    event=alert|recovery|null, history_known=bool, code=history_unknown|decision_ready,
    next_action=inspect_workflow_history|none. GITHUB_OUTPUT remains event=<value>.
    No JSON opt-in changes posting, debounce, history bounds or checkpoint policy.
    """

    SENTINEL = "REMOTE_SECRET_SENTINEL_" + "untrusted-" * 512

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir=os.environ.get("PAPERCLIP_SCRATCH_DIR"))
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.output = self.dir / "github-output"
        for obj, name in ((urllib.request, "urlopen"),
                          (urllib.request, "build_opener"), (alert, "post")):
            guard = mock.patch.object(obj, name, side_effect=AssertionError(
                "external transport or posting is forbidden in decide-only fixtures"))
            guard.start()
            self.addCleanup(guard.stop)
        # No incident issue is open in these fixtures (reconcile is tested
        # with SyntheticAlertTests).
        reconcile = mock.patch.object(alert, "open_issue_without_incident", return_value=False)
        reconcile.start()
        self.addCleanup(reconcile.stop)

    def env(self, current="failure"):
        # No real credential is needed to decide an event.
        return {"GITHUB_TOKEN": "offline-test-value", "GITHUB_REPOSITORY": "owner/repo",
                "GITHUB_RUN_ID": "999", "RUN_ID": "999", "FORCE_FAIL": "false",
                "PROBE_OUTCOME": current, "GITHUB_OUTPUT": str(self.output)}

    def run_row(self, run_id=100, number=99):
        return {"id": run_id, "run_number": number, "event": "schedule",
                "status": "completed", "conclusion": "success"}

    def run_page(self):
        return {"total_count": 2, "workflow_runs": [self.run_row(999, 100), self.run_row()]}

    def jobs_page(self, environment="staging", probe="success", delivery="skipped",
                  decide="success", job=None):
        return {"total_count": 1, "jobs": [{
            "id": 200, "name": history.JOB_NAMES[environment], "status": "completed",
            "conclusion": job or probe, "steps": [
                {"number": 1, "name": history.PROBE_STEPS[environment],
                 "status": "completed", "conclusion": probe},
                {"number": 2, "name": history.DECIDE_STEPS[environment],
                 "status": "completed", "conclusion": decide},
                {"number": 3, "name": history.ALERT_STEPS[environment],
                 "status": "completed", "conclusion": delivery},
            ]}]}

    def malformed_cases(self, environment="staging"):
        """Independent one-field mutations of complete Actions-shaped controls."""
        import copy

        cases = []
        for label, value in (("null", None), ("array", []), ("text", self.SENTINEL),
                             ("boolean", True), ("integer", 7)):
            cases.extend((("runs-root-" + label, value, self.jobs_page(environment)),
                          ("jobs-root-" + label, self.run_page(), value)))
        for label, value in (("missing", {}), ("null", None),
                             ("object", {"poison": self.SENTINEL}),
                             ("text", self.SENTINEL), ("member", [None])):
            runs, jobs = self.run_page(), self.jobs_page(environment)
            if label == "missing":
                del runs["workflow_runs"]
                del jobs["jobs"]
            else:
                runs["workflow_runs"], jobs["jobs"] = value, value
            cases.extend((("runs-collection-" + label, runs, self.jobs_page(environment)),
                          ("jobs-collection-" + label, self.run_page(), jobs)))
        bad_numbers = (None, True, False, 0, -1, 1.5, 100.0, float("nan"),
                       float("inf"), "100", self.SENTINEL, [], {})
        for field in ("id", "run_number"):
            for index, value in enumerate(bad_numbers):
                runs = self.run_page()
                runs["workflow_runs"][1][field] = value
                cases.append((f"run-{field}-{index}", runs, self.jobs_page(environment)))
            runs = self.run_page()
            del runs["workflow_runs"][1][field]
            cases.append(("run-missing-" + field, runs, self.jobs_page(environment)))
        for root in ("runs", "jobs"):
            for index, value in enumerate((None, True, -1, 1.5, "2", self.SENTINEL, [], {})):
                runs, jobs = self.run_page(), self.jobs_page(environment)
                (runs if root == "runs" else jobs)["total_count"] = value
                cases.append((f"{root}-count-{index}", runs, jobs))
            runs, jobs = self.run_page(), self.jobs_page(environment)
            (runs if root == "runs" else jobs)["total_count"] = 0
            cases.append((root + "-count-less-than-returned", runs, jobs))
        for root, member in (("runs", "workflow_runs"), ("jobs", "jobs")):
            for index, value in enumerate((None, self.SENTINEL, True, [])):
                runs, jobs = self.run_page(), self.jobs_page(environment)
                body = runs if root == "runs" else jobs
                body[member].append(value)
                body["total_count"] += 1
                cases.append((f"{root}-mixed-member-{index}", runs, jobs))
        for index, value in enumerate((None, True, 3, [], {})):
            runs = self.run_page()
            runs["workflow_runs"][1]["event"] = value
            cases.append((f"run-event-{index}", runs, self.jobs_page(environment)))
        jobs = self.jobs_page(environment)
        jobs["total_count"] = 2
        cases.append(("jobs-incomplete-count", self.run_page(), jobs))
        runs = self.run_page()
        runs["workflow_runs"].append(copy.deepcopy(runs["workflow_runs"][1]))
        runs["total_count"] = 3
        cases.append(("duplicate-run-id", runs, self.jobs_page(environment)))
        runs = self.run_page()
        runs["workflow_runs"].append(self.run_row(101, 99))
        runs["total_count"] = 3
        cases.append(("ambiguous-run-order", runs, self.jobs_page(environment)))
        for label, value in (("null", None), ("text", self.SENTINEL),
                             ("object", {}), ("boolean", False)):
            jobs = self.jobs_page(environment)
            jobs["jobs"][0]["steps"] = value
            cases.append(("steps-collection-" + label, self.run_page(), jobs))
        for label, value in (("null", None), ("text", self.SENTINEL), ("array", [])):
            jobs = self.jobs_page(environment)
            jobs["jobs"][0]["steps"].append(value)
            cases.append(("step-member-" + label, self.run_page(), jobs))
        for location in ("job", "probe", "decide", "alert"):
            for index, value in enumerate((self.SENTINEL, True, 3, [], {})):
                jobs = self.jobs_page(environment)
                target = jobs["jobs"][0]
                if location != "job":
                    target = target["steps"][("probe", "decide", "alert").index(location)]
                target["conclusion"] = value
                cases.append((f"{location}-unsupported-conclusion-{index}", self.run_page(), jobs))
            for index, value in enumerate((None, [], {}, 3)):
                jobs = self.jobs_page(environment)
                target = jobs["jobs"][0]
                if location != "job":
                    target = target["steps"][("probe", "decide", "alert").index(location)]
                target["name"] = value
                cases.append((f"{location}-malformed-name-{index}", self.run_page(), jobs))
        # Identical duplicates are still ambiguous; a conflicting second match
        # must not be ignored just because a plausible first match was found.
        for location in ("job", "probe", "decide", "alert"):
            for conflicting in (False, True):
                for reverse in (False, True):
                    jobs = self.jobs_page(environment)
                    items = jobs["jobs"] if location == "job" else jobs["jobs"][0]["steps"]
                    index = 0 if location == "job" else ("probe", "decide", "alert").index(location)
                    duplicate = copy.deepcopy(items[index])
                    if conflicting:
                        duplicate["conclusion"] = "failure"
                    items.append(duplicate)
                    if location == "job":
                        jobs["total_count"] = 2
                    if reverse:
                        items.reverse()
                    cases.append((f"duplicate-{location}-{conflicting}-{reverse}",
                                  self.run_page(), jobs))
        return cases

    def reader(self, runs, jobs):
        import copy
        import re
        from urllib.parse import urlparse, parse_qs

        calls = []

        def get(path, _token):
            calls.append(path)
            if "/actions/workflows/" in path:
                # A malformed full first page must not be silently skipped.
                page = int(parse_qs(urlparse(path).query).get("page", ["1"])[0])
                return copy.deepcopy(runs if page == 1 else {"total_count": 2, "workflow_runs": []})
            if not re.search(r"/actions/runs/(100|99)/jobs\?", path):
                raise AssertionError("history constructed a jobs URL from an unadmitted ID")
            return copy.deepcopy(jobs)

        return get, calls

    def assert_safe_history_error(self, operation):
        try:
            operation()
        except history.HistoryError as error:
            self.assertEqual(getattr(error, "code", None), "history_unknown")
            self.assertEqual(getattr(error, "next_action", None), "inspect_workflow_history")
            self.assertLessEqual(len(str(error)), 240)
            self.assertIn("history", str(error).lower())
            self.assertNotIn("REMOTE_SECRET_SENTINEL", str(error))
            self.assertNotIn("untrusted-", str(error))
            self.assertNotIn("Traceback", str(error))
        except Exception as error:
            self.fail(f"{type(error).__name__} escaped instead of a safe HistoryError")
        else:
            self.fail("malformed or ambiguous history was accepted as known history")

    def invoke(self, get, current, environment="staging", json_mode=False):
        self.output.unlink(missing_ok=True)
        out, err = io.StringIO(), io.StringIO()
        args = ["--env", environment, "--evidence", str(self.dir / "absent-evidence.json"),
                "--decide-only"] + (["--json"] if json_mode else [])
        with mock.patch.dict(os.environ, self.env(current), clear=True), \
                mock.patch.object(history, "_get", side_effect=get), \
                redirect_stdout(out), redirect_stderr(err):
            try:
                code = alert.main(args)
            except (Exception, SystemExit) as error:
                self.fail(f"decide-only escaped {type(error).__name__} instead of returning a decision")
        stdout, stderr = out.getvalue(), err.getvalue()
        for text in (stdout, stderr):
            self.assertNotIn("REMOTE_SECRET_SENTINEL", text)
            self.assertNotIn("untrusted-", text)
            self.assertNotIn("offline-test-value", text)
            self.assertNotIn("Traceback", text)
            self.assertLessEqual(len(text.encode("utf-8")), 2048)
        self.assertTrue(self.output.exists(), "decide-only lost its GITHUB_OUTPUT record")
        return code, stdout, stderr, self.output.read_text()

    def test_every_malformed_case_preserves_failed_and_healthy_decide_policy(self):
        # Running the actual entry point catches raw exceptions that bypass the
        # HistoryError policy, not merely parsers that reject a fixture in isolation.
        for environment in ("staging", "prod"):
            for label, runs, jobs in self.malformed_cases(environment):
                for current, want_code, want_event in (("failure", 0, "event=alert\n"),
                                                       ("success", 1, "event=\n")):
                    with self.subTest(env=environment, case=label, current=current):
                        get, _ = self.reader(runs, jobs)
                        code, stdout, stderr, output = self.invoke(get, current, environment)
                        self.assertEqual(code, want_code)
                        self.assertEqual(output, want_event)
                        self.assertEqual(stdout, "", "text-mode decision must stay stdout-compatible")
                        self.assertIn("synthetic_alert:", stderr)

    def timeline(self, samples, job_conclusions=None):
        fake = SyntheticAlertTests.fake_history(self, samples, job_conclusions=job_conclusions)

        def get(path, token):
            body = fake(path, token)
            if "workflow_runs" in body:
                for run in body["workflow_runs"]:
                    if run["id"] == 99999:
                        run["id"] = 999
            return body

        return get, fake

if __name__ == "__main__":
    unittest.main()
