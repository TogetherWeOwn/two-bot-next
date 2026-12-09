"""Offline slow-burn tracker fixtures; stdlib only, no network access."""

import importlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
tracker = importlib.import_module("slow_burn_tracker")

REPO = "TogetherWeOwn/two-bot-next"
RUN_URL = "https://github.com/TogetherWeOwn/two-bot-next/actions/runs/1"
NODE = shutil.which("node")
DRIVER = Path(__file__).resolve().parent.parent / "wrangler" / "scripts" / "slow-burn-decide.mjs"

def setUpModule():
    # main() defaults its ring, coverage and evidence paths to the cwd. Run
    # the module from private scratch so the suite never writes into the
    # checkout it was started from.
    scratch = tempfile.TemporaryDirectory(prefix="slow-burn-tracker-cwd-")
    previous = Path.cwd()
    os.chdir(scratch.name)
    unittest.addModuleCleanup(scratch.cleanup)
    unittest.addModuleCleanup(os.chdir, previous)

def base_env(extra=None):
    env = {"GITHUB_REPOSITORY": REPO, "GITHUB_RUN_ID": "1",
           "GITHUB_SERVER_URL": "https://github.com", "GH_TOKEN": "test-token"}
    env.update(extra or {})
    return env

class FakeGh:
    """In-memory `gh issue` double driven by argv inspection."""

    def __init__(self, issues=None):
        self.issues = issues if issues is not None else []
        self.calls = []
        self.bodies = []
        self.next_number = max([issue["number"] for issue in self.issues] + [0]) + 1

    def __call__(self, argv, **kwargs):
        self.calls.append(argv)
        if "--body-file" in argv:
            body_file = Path(argv[argv.index("--body-file") + 1])
            self.bodies.append(body_file.read_text(encoding="utf-8"))
        verb = argv[2]
        if verb == "list":
            return mock.Mock(returncode=0, stdout=json.dumps(self.issues), stderr="")
        if verb == "create":
            number = self.next_number
            self.next_number += 1
            title = argv[argv.index("--title") + 1]
            self.issues.append({"number": number, "title": title, "body": ""})
            return mock.Mock(
                returncode=0,
                stdout=f"https://github.com/{REPO}/issues/{number}\n", stderr="")
        if verb == "comment":
            return mock.Mock(returncode=0, stdout="", stderr="")
        if verb == "edit":
            return mock.Mock(returncode=0, stdout="", stderr="")
        if verb == "close":
            number = int(argv[3])
            self.issues = [issue for issue in self.issues if issue["number"] != number]
            return mock.Mock(returncode=0, stdout="", stderr="")
        raise AssertionError(f"unexpected gh call: {argv}")

class TrackerUnitTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def test_body_is_public_safe(self):
        body = tracker.issue_body("https://staging.example", RUN_URL, 1_700_000_000, False)
        for secret in ("METRICS_SCRAPE_TOKEN", "Bearer", "GH_TOKEN", "TOG-"):
            self.assertNotIn(secret, body)
        self.assertIn(tracker.RUNBOOK_URL, body)

    def test_unconfigured_fails_closed_naming_the_unset_binding(self):
        cases = (
            ({"STAGING_WORKER_URL": "", "METRICS_SCRAPE_TOKEN": ""},
             ("STAGING_WORKER_URL", "METRICS_SCRAPE_TOKEN")),
            ({"STAGING_WORKER_URL": "https://staging.example",
              "METRICS_SCRAPE_TOKEN": ""}, ("METRICS_SCRAPE_TOKEN",)),
            ({"STAGING_WORKER_URL": "",
              "METRICS_SCRAPE_TOKEN": "token"}, ("STAGING_WORKER_URL",)),
        )
        for extra, missing in cases:
            with self.subTest(missing=missing):
                evidence = str(self.dir / "evidence.json")
                with mock.patch("sys.stdout") as stdout:
                    with mock.patch.object(
                            tracker.urllib.request, "build_opener",
                            side_effect=AssertionError("must not scrape")):
                        with mock.patch(
                                "subprocess.run",
                                side_effect=AssertionError("gh must not run")):
                            code = tracker.main(
                                ["--evidence-out", evidence, "--exposition-out",
                                 str(self.dir / "expo.prom")],
                                base_env(extra))
                self.assertEqual(code, 1)
                out = stdout.write.call_args_list[0].args[0]
                self.assertIn("::error::", out)
                for name in missing:
                    self.assertIn(name, out)
                for name in set(extra) - set(missing):
                    self.assertNotIn(name, out)
                stored = json.loads(Path(evidence).read_text())
                self.assertEqual(stored["verdict"], "unconfigured")
                self.assertEqual(stored["action"], "none")

    def test_scrape_failure_never_reconciles(self):
        evidence = str(self.dir / "evidence.json")
        env = base_env({"STAGING_WORKER_URL": "https://staging.example",
                        "METRICS_SCRAPE_TOKEN": "token"})
        dead = mock.Mock()
        dead.open.side_effect = tracker.urllib.error.URLError("down")
        with mock.patch.object(tracker.urllib.request, "build_opener",
                               return_value=dead):
            with mock.patch("subprocess.run",
                             side_effect=AssertionError("gh must not run")):
                code = tracker.main(
                    ["--evidence-out", evidence, "--exposition-out",
                     str(self.dir / "expo.prom")],
                    env)
        self.assertEqual(code, 1)
        stored = json.loads(Path(evidence).read_text())
        self.assertEqual(stored["verdict"], "unknown")
        self.assertEqual(stored["action"], "none")

    def test_fire_creates_one_issue(self):
        fake = FakeGh()
        with mock.patch("subprocess.run", fake):
            action, number = tracker.reconcile(
                repo=REPO, token="t", label="slow-burn",
                prefix=tracker.TITLE_PREFIX, origin="fixture:fire",
                run_url=RUN_URL, now=1_700_000_000,
                slow=True, fast_also=False, dry_run=False)
        self.assertEqual(action, "created")
        self.assertEqual(number, 1)
        creates = [call for call in fake.calls if call[2] == "create"]
        self.assertEqual(len(creates), 1)

    def test_refire_while_open_neither_duplicates_nor_spams(self):
        now = 1_700_000_000
        body = tracker.with_marker("firing", now - 3600)
        fake = FakeGh([{"number": 7,
                        "title": tracker.issue_title(tracker.TITLE_PREFIX),
                        "body": body}])
        with mock.patch("subprocess.run", fake):
            action, number = tracker.reconcile(
                repo=REPO, token="t", label="slow-burn",
                prefix=tracker.TITLE_PREFIX, origin="fixture:fire",
                run_url=RUN_URL, now=now,
                slow=True, fast_also=False, dry_run=False)
        self.assertEqual((action, number), ("already-open", 7))
        writes = [call for call in fake.calls if call[2] in ("create", "comment")]
        self.assertEqual(writes, [])

    def test_clear_closes_with_a_resolve_comment(self):
        fake = FakeGh([{"number": 7,
                        "title": tracker.issue_title(tracker.TITLE_PREFIX),
                        "body": tracker.with_marker("firing", 1_700_000_000)}])
        with mock.patch("subprocess.run", fake):
            action, number = tracker.reconcile(
                repo=REPO, token="t", label="slow-burn",
                prefix=tracker.TITLE_PREFIX, origin="https://staging.example",
                run_url=RUN_URL, now=1_700_000_000 + 8 * 3600,
                slow=False, fast_also=False, dry_run=False)
        self.assertEqual((action, number), ("closed", 7))
        verbs = sorted(call[2] for call in fake.calls if call[2] != "list")
        self.assertEqual(verbs, ["close", "comment"])
        self.assertEqual(fake.issues, [])

    def test_clear_with_none_open_is_a_noop(self):
        fake = FakeGh()
        with mock.patch("subprocess.run", fake):
            action, number = tracker.reconcile(
                repo=REPO, token="t", label="slow-burn",
                prefix=tracker.TITLE_PREFIX, origin="https://staging.example",
                run_url=RUN_URL, now=1_700_000_000,
                slow=False, fast_also=False, dry_run=False)
        self.assertEqual((action, number), ("none-open", None))
        writes = [call for call in fake.calls if call[2] != "list"]
        self.assertEqual(writes, [])

    def test_body_scratch_cleanup_failure_keeps_the_completed_write(self):
        # gh has already accepted the write; a cleanup fault must not turn
        # that into a failure with no receipt for the completed action.
        fake = FakeGh()
        with mock.patch("subprocess.run", fake), \
                mock.patch.object(tracker.tempfile.TemporaryDirectory, "cleanup",
                                  side_effect=OSError("busy")):
            tracker.gh_with_body(["comment", "7"], "body", REPO, "t")
        self.assertEqual(fake.bodies, ["body"])

    def test_held_verdict_decides_nothing(self):
        evidence = str(self.dir / "evidence.json")
        held = {"slow": False, "fast": False, "held": True, "ring": [],
                "slowCovered": False}
        with mock.patch.object(tracker, "run_driver", return_value=held):
            with mock.patch("subprocess.run",
                             side_effect=AssertionError("gh must not run")):
                code = tracker.main(
                    ["--fixture", "fire", "--evidence-out", evidence,
                     "--exposition-out", str(self.dir / "expo.prom")],
                    base_env())
        self.assertEqual(code, 0)
        stored = json.loads(Path(evidence).read_text())
        self.assertEqual(stored["verdict"], "held")
        self.assertEqual(stored["action"], "none")

    def test_uncovered_windows_never_close_and_keep_the_ring(self):
        # Slow windows without full history are unknown, not clear: the open
        # card stays open, yet the ring still persists so history rebuilds.
        now = 1_700_000_000
        body = tracker.with_marker("firing", now - 3600)
        fake = FakeGh([{"number": 7,
                        "title": tracker.issue_title(tracker.TITLE_PREFIX),
                        "body": body}])
        next_ring = [{"t": now, "received": 10, "duplicate": 0, "fastMoves": 9}]
        uncovered = {"slow": False, "fast": False, "held": False,
                     "ring": next_ring, "slowCovered": False}
        ring_path = str(self.dir / "ring.json")
        evidence = str(self.dir / "evidence.json")
        env = base_env({"STAGING_WORKER_URL": "https://staging.example",
                        "METRICS_SCRAPE_TOKEN": "token"})
        with mock.patch.object(tracker, "scrape_metrics", return_value="expo"):
            with mock.patch.object(tracker, "run_driver", return_value=uncovered):
                with mock.patch("subprocess.run", fake):
                    code = tracker.main(
                        ["--ring", ring_path, "--evidence-out", evidence,
                         "--exposition-out", str(self.dir / "expo.prom")],
                        env)
        self.assertEqual(code, 0)
        stored = json.loads(Path(evidence).read_text())
        self.assertEqual(stored["verdict"], "unknown")
        self.assertEqual(stored["action"], "none")
        self.assertIsNone(stored["issue"])
        self.assertEqual(fake.calls, [])
        self.assertEqual(len(fake.issues), 1)
        self.assertEqual(json.loads(Path(ring_path).read_text()), next_ring)

    def drive_unknown_loop(self, step, runs, start=1_700_000_000):
        """Drive live unknown runs from an empty ring with no sidecar.

        Mocks the scrape and the verdict (always uncovered) so the loop
        proves the tracker warning, not the evaluator: the evaluator pins
        that 420/590 s spacings stay uncovered in the driver tests below.
        Returns (warn_chunks, last_evidence, ring_path, coverage_path).
        """
        ring_path = self.dir / "ring.json"
        coverage_path = self.dir / "coverage.json"
        evidence = str(self.dir / "evidence.json")
        env = base_env({"STAGING_WORKER_URL": "https://staging.example",
                        "METRICS_SCRAPE_TOKEN": "token"})

        def uncovered_driver(*args, **kwargs):
            tick = int(tracker.time.time())
            return {"slow": False, "fast": False, "held": False,
                    "ring": [{"t": tick, "received": 50,
                              "duplicate": 0, "fastMoves": 48}],
                    "slowCovered": False}

        warn_chunks = []
        last_writes = []
        with mock.patch.object(tracker, "scrape_metrics", return_value="expo"):
            with mock.patch.object(tracker, "run_driver",
                                   side_effect=uncovered_driver):
                for index in range(runs):
                    tick = start + index * step
                    with mock.patch.object(tracker.time, "time",
                                            return_value=tick):
                        with mock.patch("sys.stdout") as stdout:
                            code = tracker.main(
                                ["--ring", str(ring_path), "--coverage-path",
                                 str(coverage_path), "--evidence-out", evidence,
                                 "--exposition-out",
                                 str(self.dir / "expo.prom")],
                                env)
                    self.assertEqual(code, 0)
                    last_writes = [call.args[0] for call in
                                   stdout.write.call_args_list]
                    warn_chunks = [chunk for chunk in last_writes
                                   if "::warning::" in chunk]
        stored = json.loads(Path(evidence).read_text())
        return warn_chunks, stored, ring_path, coverage_path

    def test_dry_run_writes_nothing(self):
        fake = FakeGh()
        with mock.patch("subprocess.run", fake):
            action, _ = tracker.reconcile(
                repo=REPO, token="t", label="slow-burn-test",
                prefix=tracker.TITLE_PREFIX, origin="fixture:fire",
                run_url=RUN_URL, now=1_700_000_000,
                slow=True, fast_also=False, dry_run=True)
        self.assertEqual(action, "would-create")
        writes = [call for call in fake.calls if call[2] != "list"]
        self.assertEqual(writes, [])

@unittest.skipUnless(NODE and DRIVER.exists(), "node driver integration needs node")
class TrackerDriverTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # Hand-built cadence fixtures need every companion series a Worker
        # scrape requires; keep fixture_inputs itself under test unchanged.
        fixture = (DRIVER.parent.parent / "test" / "fixtures" / "metrics.ts").as_uri()
        import subprocess
        completed = subprocess.run(
            [NODE, "--input-type=module", "-e",
             f"import {{ metricsLines }} from {json.dumps(fixture)};"
             'process.stdout.write(metricsLines().filter(line => '
             '!line.startsWith(\'two_bot_voice_joins_received_total \') && '
             '!line.startsWith(\'two_bot_voice_join_refused_total{reason="duplicate"} \') && '
             '!line.startsWith(\'two_bot_voice_join_to_move_seconds_bucket{le="5"} \')'
             ').join("\\n") + "\\n");'],
            capture_output=True, text=True, timeout=10, check=True)
        cls.companion_exposition = completed.stdout

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def run_fixture(self, kind):
        now = int(time.time())
        exposition, ring = tracker.fixture_inputs(kind, now)
        expo = self.dir / "expo.prom"
        expo.write_text(exposition, encoding="utf-8")
        ring_path = self.dir / "ring.json"
        ring_path.write_text(json.dumps(ring), encoding="utf-8")
        return tracker.run_driver(NODE, str(DRIVER), expo, ring_path, now)

    def run_burn_loop(self, step_fn, snapshots):
        """Replay a sustained 8x burn at the given per-step spacings."""
        now = int(time.time())
        stamps = [now]
        for index in range(snapshots):
            stamps.append(stamps[-1] - step_fn(index))
        stamps = sorted(stamps)[:-1]
        ring = []
        received = 0
        fast = 0
        for tick in stamps:
            received += 25
            fast += 24
            ring.append({"t": tick, "received": received, "duplicate": 0,
                         "fastMoves": fast})
        received += 25
        fast += 24
        exposition = self.companion_exposition + (
            f"two_bot_voice_joins_received_total {received}\n"
            f'two_bot_voice_join_refused_total{{reason="duplicate"}} 0\n'
            f'two_bot_voice_join_to_move_seconds_bucket{{le="5"}} {fast}\n'
        )
        expo = self.dir / "expo.prom"
        expo.write_text(exposition, encoding="utf-8")
        ring_path = self.dir / "ring.json"
        ring_path.write_text(json.dumps(ring), encoding="utf-8")
        return tracker.run_driver(NODE, str(DRIVER), expo, ring_path, now)

class TrackerCacheDuplicateKeyTests(unittest.TestCase):
    """Duplicate keys in the cached ring/sidecar rebuild, like other malformed cache data."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def test_duplicate_key_sidecar_rebuilds(self):
        sidecar = self.dir / "coverage.json"
        sidecar.write_text('{"last_covered": 100, "last_covered": 9999999999}',
                           encoding="utf-8")
        self.assertEqual(tracker._load_sidecar_dict(str(sidecar)), {})
        self.assertIsNone(tracker.load_covered_at(str(sidecar)))

# Keep protected intake acceptance tests in the existing CI entrypoint.
from test_slow_burn_tracker_intake_acceptance import TrackerIntakeAcceptanceTests
from test_slow_burn_tracker_scratch_acceptance import TrackerScratchAcceptanceTests

if __name__ == "__main__":
    unittest.main()
