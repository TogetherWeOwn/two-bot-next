"""Offline pins for scripts/post_deploy_watch.py.

No network: time is scripted, Cloudflare is faked in memory, the probes are a
scripted fetch, and the error-rate gate is a stub that never spawns node.
"""

import contextlib
from http.client import HTTPResponse
import io
import json
import os
import sys
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
# E402-safe by convention: every scripts/ test adds its own directory first.
import staging_rollout as base
import post_deploy_watch as watcher
from test_worker_container_rollback import FakeClient

SHA = "0123456789abcdef0123456789abcdef01234567"
VERSION = "11111111-1111-4111-8111-111111111111"
OTHER = "22222222-2222-4222-8222-222222222222"
URL = "https://two-bot-next-production.5150.workers.dev"
DEPLOY_ID = "2026.12.04.1+0123456"
CUT_START = 1796342400


def metrics(*, success=1, failure=0, last_success=CUT_START + 1, deploy_id=DEPLOY_ID):
    return (
        f'two_bot_build_info{{deploy_id="{deploy_id}"}} 1\n'
        f'two_bot_job_runs_total{{job="scheduled_events",outcome="success"}} {success}\n'
        f'two_bot_job_runs_total{{job="scheduled_events",outcome="failure"}} {failure}\n'
        f'two_bot_job_last_success_timestamp_seconds{{job="scheduled_events"}} {last_success}\n'
    ).encode()


def watch_inputs(clock, scrape_fn=lambda _: metrics()):
    return {"deploy_id": DEPLOY_ID, "cut_start": CUT_START, "scrape_fn": scrape_fn,
            "wall_time": lambda: CUT_START + 180 + clock.t}


class Clock:
    def __init__(self):
        self.t = 0.0

    def now(self):
        return self.t

    def sleep(self, seconds):
        self.t += seconds


def serving(versions):
    """Deployments route answering the next version from `versions` (last one repeats)."""
    seq = list(versions)

    def handler():
        version = seq.pop(0) if len(seq) > 1 else seq[0]
        if version is None:
            return {"success": False}
        return {"success": True, "result": {"deployments": [
            {"versions": [{"version_id": version, "percentage": 100}]}]}}
    return {("GET", f"/workers/scripts/{watcher.WORKER}/deployments"): handler}


def readyz(revision=SHA, gateway="ready"):
    return json.dumps({"components": [["process", "ready"], ["gateway", gateway]],
                       "build_revision": revision, "build_id": "1-1"}).encode()


def fetcher(answers):
    """A fetch returning (status, body) per URL suffix from a callable or a constant."""
    def fetch(url):
        answer = answers[url.rsplit("/", 1)[-1]]
        return answer() if callable(answer) else answer
    return fetch


HEALTHY = {"health": (200, b"{}"), "readyz": (200, readyz())}


class StubGate:
    """A gate whose windows finish `sample` scripted seconds after they start.

    `verdict_at(start)` decides each window's verdict from its start time;
    `verdicts` (a list) is consumed in order when given instead.
    """

    def __init__(self, verdicts=None, verdict_at=None):
        self.verdicts = list(verdicts) if verdicts is not None else None
        self.verdict_at = verdict_at or (lambda start: "pass")
        self.started, self.stopped, self.errors, self.windows = 0, 0, 0, []
        self.clock, self.window = None, None

    def start(self, sample_seconds):
        self.started += 1
        self.window = (self.clock.t, sample_seconds)
        self.windows.append(self.window)

    def poll(self):
        if self.window is None or self.clock.t < self.window[0] + self.window[1]:
            return None
        start, self.window = self.window[0], None
        if self.verdicts is not None:
            return self.verdicts.pop(0) if self.verdicts else "pass"
        return self.verdict_at(start)

    def stop(self):
        self.stopped += 1


def run(answers=None, versions=(VERSION,), gate=None, duration=watcher.DURATION_SECONDS,
        scrape_fn=lambda _: metrics()):
    clock = Clock()
    gate = gate or StubGate()
    gate.clock = clock
    evidence = watcher.watch(url=URL, sha=SHA, version=VERSION, client=FakeClient(serving(versions)),
                             gate=gate, now=clock.now, sleep=clock.sleep,
                             fetch_fn=fetcher(answers or HEALTHY), duration=duration,
                             **watch_inputs(clock, scrape_fn))
    return evidence, gate, clock


class ReadyTests(unittest.TestCase):
    def test_health_and_readiness_require_a_direct_response(self):
        for path in ("/health", "/readyz"):
            with self.subTest(path=path), mock.patch.object(watcher, "no_redirect_opener") as make_opener:
                url = URL + path
                opener = make_opener.return_value
                opener.open.side_effect = urllib.error.HTTPError(url, 302, "moved", {}, io.BytesIO())
                self.assertEqual(watcher.fetch(url), (302, b""))
                self.assertEqual(opener.open.call_args.args[0].full_url, url)

    def test_only_health_200_and_ready_gateway_on_the_promoted_revision_pass(self):
        cases = {
            "ready": (HEALTHY, (True, "ready")),
            "health down": ({**HEALTHY, "health": (503, b"")}, (False, "health_not_200")),
            "transport": ({**HEALTHY, "health": (0, b"")}, (False, "health_not_200")),
            "parked": ({**HEALTHY, "readyz": (503, readyz(gateway="starting"))}, (False, "readyz_not_200")),
            "gateway": ({**HEALTHY, "readyz": (200, readyz(gateway="down"))}, (False, "gateway_not_ready")),
            "old build": ({**HEALTHY, "readyz": (200, readyz(revision="f" * 40))}, (False, "revision_mismatch")),
            "not json": ({**HEALTHY, "readyz": (200, b"<html>")}, (False, "readyz_not_json")),
            "duplicate keys": ({**HEALTHY, "readyz": (200, b'{"a": 1, "a": 2}')}, (False, "readyz_not_json")),
            "over cap": ({**HEALTHY, "readyz": (200, b" " * (watcher.MAX_READYZ_BYTES + 1))},
                         (False, "readyz_over_cap")),
        }
        for name, (answers, expected) in cases.items():
            with self.subTest(name):
                self.assertEqual(watcher.ready(URL, SHA, fetcher(answers)), expected)


class ScrapeTests(unittest.TestCase):
    def test_scheduled_events_scrape_uses_the_bounded_no_redirect_bearer_path(self):
        response = mock.MagicMock(status=200, length=0)
        response.__enter__.return_value = response
        response.read.return_value = metrics()
        with mock.patch.dict(os.environ, {"METRICS_SCRAPE_TOKEN": "synthetic-token"}, clear=True), \
                mock.patch.object(watcher, "no_redirect_opener") as make_opener:
            opener = make_opener.return_value
            opener.open.return_value = response
            self.assertEqual(watcher.scrape(URL), metrics())
            request = opener.open.call_args.args[0]
            self.assertEqual(request.full_url, URL + "/ops/metrics")
            self.assertEqual(request.get_header("Authorization"), "Bearer synthetic-token")
            response.read.assert_called_once_with(watcher.MAX_METRICS_BYTES + 1)
            for body, unread in ((metrics(), 1), (b" " * (watcher.MAX_METRICS_BYTES + 1), 0)):
                response.read.return_value, response.length = body, unread
                self.assertIsNone(watcher.scrape(URL))
            for remaining in (0, 1):
                wire = f"HTTP/1.1 200 OK\r\nContent-Length: {len(metrics()) + remaining}\r\n\r\n".encode()
                response = HTTPResponse(mock.Mock(makefile=mock.Mock(return_value=io.BytesIO(wire + metrics()))))
                response.begin()
                opener.open.return_value = response
                self.assertEqual(watcher.scrape(URL), None if remaining else metrics())
            opener.open.side_effect = urllib.error.HTTPError(request.full_url, 302, "moved", {}, io.BytesIO())
            self.assertIsNone(watcher.scrape(URL))
        with mock.patch.dict(os.environ, {}, clear=True), mock.patch.object(watcher, "no_redirect_opener") as opener:
            self.assertIsNone(watcher.scrape(URL))
            opener.assert_not_called()


class WatchTests(unittest.TestCase):
    def test_scheduled_events_stale_success_leaves_the_watch_unverified(self):
        for timestamp in (CUT_START - 1, CUT_START, CUT_START + 10_000):
            with self.subTest(timestamp=timestamp):
                evidence, _, _ = run(scrape_fn=lambda _: metrics(last_success=timestamp), duration=60)
                self.assertEqual((evidence["verdict"], evidence["reason"]),
                                 ("error", "scheduled_events_unverified"))
                self.assertIsNone(evidence["scheduled_events_success_at"])

    def test_scheduled_events_fresh_success_allows_clean_after_the_health_window(self):
        samples = iter((metrics(last_success=CUT_START - 1), metrics()))
        evidence, _, clock = run(scrape_fn=lambda _: next(samples))
        self.assertEqual(evidence["verdict"], "clean")
        self.assertEqual(evidence["scheduled_events_success_at"], CUT_START + 1)
        self.assertGreaterEqual(clock.t, watcher.DURATION_SECONDS)

    def test_scheduled_events_first_failure_breaches_without_waiting(self):
        for sample in (metrics(success=0, failure=1, last_success=0), metrics(failure=1)):
            with self.subTest(sample=sample):
                evidence, _, clock = run(scrape_fn=lambda _: sample)
                self.assertEqual((evidence["verdict"], evidence["reason"]),
                                 ("breach", "scheduled_events_failure"))
                self.assertLess(clock.t, watcher.DURATION_SECONDS)

    def test_scheduled_events_failure_rechecks_supersession_before_rollback(self):
        evidence, _, _ = run(versions=(VERSION, OTHER),
                             scrape_fn=lambda _: metrics(success=0, failure=1, last_success=0))
        self.assertEqual((evidence["verdict"], evidence["reason"]),
                         ("superseded", "version_no_longer_serving"))

    def test_scheduled_events_failure_at_close_still_breaches(self):
        samples = iter([metrics(last_success=0)] * 4 + [metrics(failure=1)])
        evidence, _, clock = run(scrape_fn=lambda _: next(samples), duration=10)
        self.assertEqual(evidence["reason"], "scheduled_events_failure")
        self.assertEqual(clock.t, 40)

    def test_scheduled_events_success_requires_readable_serving_version_at_close(self):
        cases = ((OTHER, "superseded", "version_no_longer_serving"),
                 (None, "error", "cloudflare_unreadable"))
        for current, verdict, reason in cases:
            with self.subTest(current=current):
                # This window finishes before the next periodic version read.
                evidence, _, _ = run(versions=(VERSION, current), duration=20)
                self.assertEqual(evidence["scheduled_events_success_at"], CUT_START + 1)
                self.assertEqual((evidence["verdict"], evidence["reason"]), (verdict, reason))

    def test_scheduled_events_rejects_missing_ambiguous_or_wrong_build_evidence(self):
        cases = (None, b"", metrics(success=0), metrics(deploy_id="2026.12.04.2+0123456"),
                 metrics() + metrics(), metrics().replace(b"} 1\n", b"} NaN\n"))
        for sample in cases:
            with self.subTest(sample=sample):
                evidence, _, _ = run(scrape_fn=lambda _: sample, duration=60)
                self.assertEqual(evidence["verdict"], "error")

    def test_a_healthy_window_is_clean_after_30_minutes(self):
        evidence, gate, clock = run()
        self.assertEqual((evidence["verdict"], evidence["reason"]), ("clean", "no_breach"))
        self.assertGreaterEqual(clock.t, watcher.DURATION_SECONDS)
        # Readiness keeps polling while the final window finishes.
        self.assertGreaterEqual(evidence["polls"], watcher.DURATION_SECONDS // watcher.POLL_SECONDS)
        self.assertLessEqual(clock.t, watcher.DURATION_SECONDS + watcher.FINAL_GRACE_SECONDS)
        # Error-rate windows run back to back, the last one shortened so it
        # still ends near the deadline: no unjudged final minutes.
        self.assertGreaterEqual(gate.started, 7)
        last_start, last_sample = gate.windows[-1]
        self.assertGreaterEqual(last_start + last_sample, watcher.DURATION_SECONDS - watcher.SCRAPE_SLACK_SECONDS)
        self.assertEqual(gate.stopped, 1)

    def test_sustained_readiness_misses_breach_and_a_blip_does_not(self):
        polls = {"n": 0}

        def flaky():
            polls["n"] += 1
            return (503, b"") if polls["n"] % 10 == 0 else (200, b"{}")
        evidence, _, _ = run({**HEALTHY, "health": flaky})
        self.assertEqual(evidence["verdict"], "clean")
        self.assertEqual(evidence["max_miss_streak"], 1)

        start = {"n": 0}

        def dies():
            start["n"] += 1
            return (200, b"{}") if start["n"] < 30 else (503, b"")
        evidence, _, clock = run({**HEALTHY, "health": dies})
        self.assertEqual((evidence["verdict"], evidence["reason"]), ("breach", "readiness:health_not_200"))
        self.assertEqual(evidence["max_miss_streak"], watcher.MISS_LIMIT)
        self.assertLess(clock.t, watcher.DURATION_SECONDS)

    def test_a_failing_error_rate_window_breaches(self):
        evidence, gate, _ = run(gate=StubGate(["pass", "fail"]))
        self.assertEqual((evidence["verdict"], evidence["reason"]), ("breach", "rest_5xx"))
        self.assertEqual(evidence["gate_windows"], ["pass", "fail"])
        self.assertEqual(gate.stopped, 1)

    def test_unscrapeable_metrics_breach_only_when_repeated(self):
        evidence, _, _ = run(gate=StubGate(["error", "pass", "error", "pass"]))
        self.assertEqual(evidence["verdict"], "clean")
        evidence, _, _ = run(gate=StubGate(["pass", "error", "error"]))
        self.assertEqual((evidence["verdict"], evidence["reason"]), ("breach", "rest_5xx_unreadable"))

    def test_a_skipped_or_quiet_gate_never_breaches(self):
        evidence, _, _ = run(gate=StubGate(["skip"] * 20 + ["insufficient_data"] * 20))
        self.assertEqual(evidence["verdict"], "clean")

    def test_a_failure_in_the_final_minutes_is_still_caught(self):
        late = watcher.DURATION_SECONDS - 250
        evidence, _, clock = run(gate=StubGate(verdict_at=lambda start: "fail" if start >= late else "pass"))
        self.assertEqual((evidence["verdict"], evidence["reason"]), ("breach", "rest_5xx"))
        self.assertLessEqual(clock.t, watcher.DURATION_SECONDS + watcher.FINAL_GRACE_SECONDS)

    def test_a_breach_rechecks_the_serving_version_before_reporting(self):
        # The version moved between the periodic checks: never roll that back.
        reads = {"n": 0}

        def moved():
            reads["n"] += 1
            version = VERSION if reads["n"] == 1 else OTHER
            return {"success": True, "result": {"deployments": [
                {"versions": [{"version_id": version, "percentage": 100}]}]}}
        clock = Clock()
        gate = StubGate(["fail"])
        gate.clock = clock
        routes = {("GET", f"/workers/scripts/{watcher.WORKER}/deployments"): moved}
        evidence = watcher.watch(url=URL, sha=SHA, version=VERSION, client=FakeClient(routes), gate=gate,
                                 now=clock.now, sleep=clock.sleep, fetch_fn=fetcher(HEALTHY),
                                 **watch_inputs(clock))
        self.assertEqual((evidence["verdict"], evidence["reason"]), ("superseded", "version_no_longer_serving"))

    def test_a_moved_version_stops_the_watch_without_a_breach(self):
        # A newer deploy or an operator rollback took over: never roll that back.
        evidence, _, _ = run(answers={**HEALTHY, "readyz": (200, readyz(revision="f" * 40))},
                             versions=(VERSION, OTHER))
        self.assertEqual((evidence["verdict"], evidence["reason"]), ("superseded", "version_no_longer_serving"))

    def test_unreadable_cloudflare_is_an_error_not_a_rollback(self):
        evidence, _, _ = run(versions=(None,))
        self.assertEqual((evidence["verdict"], evidence["reason"]), ("error", "cloudflare_unreadable"))

    def test_a_single_skip_records_the_gap_without_respawning_windows(self):
        # The token is fixed for the run: one skip records the gap, and no
        # further error-rate windows are started.
        evidence, gate, _ = run(gate=StubGate(["skip"] * 5))
        self.assertEqual(evidence["verdict"], "clean")
        self.assertEqual(evidence["gate_windows"], ["skip"])
        self.assertEqual(gate.started, 1)

    def test_split_traffic_supersedes_instead_of_erroring(self):
        # An operator traffic split is a valid Cloudflare answer, not an
        # unreadable one: the watch stops without touching anything.
        def split():
            return {"success": True, "result": {"deployments": [
                {"versions": [{"version_id": VERSION, "percentage": 50},
                              {"version_id": OTHER, "percentage": 50}]}]}}
        clock = Clock()
        gate = StubGate(["pass"])
        gate.clock = clock
        routes = {("GET", f"/workers/scripts/{watcher.WORKER}/deployments"): split}
        evidence = watcher.watch(url=URL, sha=SHA, version=VERSION, client=FakeClient(routes), gate=gate,
                                 now=clock.now, sleep=clock.sleep, fetch_fn=fetcher(HEALTHY),
                                 **watch_inputs(clock))
        self.assertEqual((evidence["verdict"], evidence["reason"]), ("superseded", "split_traffic"))

    def test_a_breach_recheck_on_split_traffic_supersedes(self):
        # The version check passes during the watch but the traffic splits
        # before the breach re-read: still no rollback of a moved target.
        calls = {"n": 0}

        def route():
            calls["n"] += 1
            if calls["n"] < 6:
                return {"success": True, "result": {"deployments": [
                    {"versions": [{"version_id": VERSION, "percentage": 100}]}]}}
            return {"success": True, "result": {"deployments": [
                {"versions": [{"version_id": VERSION, "percentage": 50},
                              {"version_id": OTHER, "percentage": 50}]}]}}
        clock = Clock()
        gate = StubGate(["fail"])
        gate.clock = clock
        routes = {("GET", f"/workers/scripts/{watcher.WORKER}/deployments"): route}
        evidence = watcher.watch(url=URL, sha=SHA, version=VERSION, client=FakeClient(routes), gate=gate,
                                 now=clock.now, sleep=clock.sleep, fetch_fn=fetcher(HEALTHY),
                                 **watch_inputs(clock))
        self.assertEqual((evidence["verdict"], evidence["reason"]), ("superseded", "split_traffic"))


class MainTests(unittest.TestCase):
    def run_main(self, *, versions=(VERSION,), answers=None, gate=None, argv=None,
                 scrape_fn=lambda _: metrics()):
        clock = Clock()
        gate = gate or StubGate()
        gate.clock = clock
        with tempfile.TemporaryDirectory(dir=os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR")) as tmp:
            out, summary = Path(tmp) / "out", Path(tmp) / "summary"
            evidence = Path(tmp) / "watch.json"
            env = {"GITHUB_OUTPUT": str(out), "GITHUB_STEP_SUMMARY": str(summary),
                   "CLOUDFLARE_ACCOUNT_ID": "a" * 32, "CLOUDFLARE_API_TOKEN": "t"}
            stdout = io.StringIO()
            with mock.patch.dict(os.environ, env, clear=True), contextlib.redirect_stdout(stdout):
                code = watcher.main(
                    argv or ["--worker-url", URL, "--sha", SHA, "--version", VERSION,
                             "--deploy-id", DEPLOY_ID, "--cut-start", str(CUT_START),
                             "--evidence", str(evidence)],
                    client_factory=lambda account, token: FakeClient(serving(versions)),
                    gate_factory=lambda *args: gate,
                    now=clock.now, sleep=clock.sleep, fetch_fn=fetcher(answers or HEALTHY),
                    wall_time=lambda: CUT_START + 180 + clock.t, scrape_fn=scrape_fn)
            outputs = dict(line.split("=", 1) for line in out.read_text().splitlines()) if out.exists() else {}
            return code, outputs, stdout.getvalue(), json.loads(evidence.read_text()) if evidence.exists() else None

    def test_scheduled_events_verdict_reaches_the_workflow(self):
        code, outputs, _, evidence = self.run_main(scrape_fn=lambda _: metrics(failure=1))
        self.assertEqual((code, outputs["verdict"], outputs["reason"]),
                         (1, "breach", "scheduled_events_failure"))
        self.assertEqual(evidence["scheduled_events_failures"], 1)
        code, outputs, _, _ = self.run_main(scrape_fn=lambda _: None)
        self.assertEqual((code, outputs["verdict"], outputs["reason"]),
                         (3, "error", "scheduled_events_unverified"))

    def test_clean_breach_superseded_and_error_exit_codes(self):
        code, outputs, _, evidence = self.run_main()
        self.assertEqual((code, outputs["verdict"]), (0, "clean"))
        self.assertEqual(evidence["verdict"], "clean")
        code, outputs, stdout, _ = self.run_main(gate=StubGate(["fail"]))
        self.assertEqual((code, outputs["verdict"], outputs["reason"]), (1, "breach", "rest_5xx"))
        self.assertIn("::error::post-deploy watch breach", stdout)
        code, outputs, _, _ = self.run_main(versions=(VERSION, OTHER))
        self.assertEqual((code, outputs["verdict"]), (0, "superseded"))
        code, outputs, _, _ = self.run_main(versions=(None,))
        self.assertEqual((code, outputs["verdict"]), (3, "error"))

    def test_bad_inputs_refuse_before_watching(self):
        cases = ({"worker-url": "http://x"}, {"worker-url": URL + "/path"}, {"worker-url": URL + ":443"},
                 {"worker-url": URL.replace(".5150.", ".other.")}, {"sha": "abc"},
                 {"version": "v1"}, {"deploy-id": "2026.12.04.1+fffffff"}, {"cut-start": "0"})
        for overrides in cases:
            with self.subTest(overrides=overrides):
                args = {"worker-url": URL, "sha": SHA, "version": VERSION, "deploy-id": DEPLOY_ID,
                        "cut-start": str(CUT_START), "evidence": "e", **overrides}
                code, outputs, _, _ = self.run_main(argv=[item for key, value in args.items()
                                                          for item in ("--" + key, value)])
                self.assertEqual((code, outputs), (3, {}))

    def test_evidence_carries_no_remote_body(self):
        secret = b'{"components": [], "token": "do-not-leak"}'
        _, _, stdout, evidence = self.run_main(answers={**HEALTHY, "readyz": (200, secret)})
        self.assertNotIn("do-not-leak", stdout + json.dumps(evidence))


class GateProcessTests(unittest.TestCase):
    def test_gate_runs_the_reviewed_error_rate_gate_and_reads_its_verdict(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR")) as tmp:
            gate = watcher.Gate(URL, SHA, tmp, "/tooling")
            with mock.patch("subprocess.Popen") as popen:
                gate.start()
                argv = popen.call_args.args[0]
                self.assertEqual(argv[:2], ["node", "/tooling/wrangler/scripts/promotion-error-gate.mjs"])
                self.assertIn("--metrics-url", argv)
                self.assertEqual(argv[argv.index("--sample-interval-seconds") + 1],
                                 str(watcher.GATE_SAMPLE_SECONDS))
                popen.return_value.poll.return_value = None
                self.assertIsNone(gate.poll())
                gate.child = popen.return_value
                popen.return_value.poll.return_value = 1
                Path(tmp, "watch-error-rate-1.json").write_text(
                    json.dumps({"verdict": "fail", "sha": SHA, "mode": "live"}))
                self.assertEqual(gate.poll(), "fail")
                # The child inherits the step environment (no env= override):
                # PRODUCTION_WORKER_URL rides along, so the gate's origin
                # allowlist admits the production origin whenever the
                # workflow step exports it (pinned by test-deploy-production).
                self.assertNotIn("env", popen.call_args.kwargs)
                gate.start()
                gate.child = popen.return_value
                Path(tmp, "watch-error-rate-2.json").write_text("not json")
                self.assertEqual(gate.poll(), "error")

    def test_gate_rejects_inconsistent_child_results_and_receipts(self):
        cases = [
            (0, {"mode": "live", "sha": SHA, "verdict": "pass"}, "pass"),
            (1, {"mode": "live", "sha": SHA, "verdict": "pass"}, "error"),
            (0, {"mode": "live", "sha": SHA, "verdict": "fail"}, "error"),
            (1, {"mode": "live", "sha": SHA, "verdict": "fail"}, "fail"),
            (0, {"mode": "live", "sha": "f" * 40, "verdict": "pass"}, "error"),
            (0, {"mode": "rehearsal", "sha": SHA, "verdict": "pass"}, "error"),
            (0, {"mode": "skip", "sha": SHA, "verdict": "pass"}, "error"),
            (0, {"mode": "skip", "sha": SHA, "verdict": "skip"}, "skip"),
            (0, {"mode": "live", "sha": SHA, "verdict": "insufficient_data"}, "insufficient_data"),
        ]
        with tempfile.TemporaryDirectory(dir=os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR")) as tmp:
            gate = watcher.Gate(URL, SHA, tmp, "/tooling")
            for code, receipt, expected in cases:
                with self.subTest(code=code, receipt=receipt), mock.patch("subprocess.Popen") as popen:
                    gate.start()
                    popen.return_value.poll.return_value = code
                    gate.evidence.write_text(json.dumps(receipt))
                    self.assertEqual(gate.poll(), expected)
            with mock.patch("subprocess.Popen") as popen:
                gate.start()
                popen.return_value.poll.return_value = 0
                gate.evidence.write_text('{"mode":"live","sha":"' + SHA + '","verdict":"pass","verdict":"pass"}')
                self.assertEqual(gate.poll(), "error")


if __name__ == "__main__":
    unittest.main()
