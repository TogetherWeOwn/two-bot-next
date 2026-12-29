import copy
import io
import json
import os
import unittest
import urllib.request
from contextlib import redirect_stderr, redirect_stdout
from unittest import mock
from urllib.parse import parse_qs, urlparse

import synthetic_alert as alert
import synthetic_alert_history as history


class AdmissionBoundaryTests(unittest.TestCase):
    def setUp(self):
        for obj, name in ((alert, "post"), (urllib.request, "build_opener")):
            guard = mock.patch.object(obj, name, side_effect=AssertionError("network forbidden"))
            guard.start()
            self.addCleanup(guard.stop)

    def test_filtered_full_pages_still_obey_reconstruction_budget(self):
        calls = []

        def get(path, _token):
            self.assertNotIn("/jobs?", path)
            calls.append(path)
            self.assertLessEqual(len(calls), 4, "filtered rows escaped the scan budget")
            page = int(parse_qs(urlparse(path).query)["page"][0])
            return {"total_count": 100, "workflow_runs": [
                {"id": 100 - page * 2 - i, "run_number": 100 - page * 2 - i,
                 "event": "workflow_dispatch"} for i in range(2)]}

        with mock.patch.object(history, "MAX_HISTORY_RUNS", 5), \
                mock.patch.object(history, "RUNS_PAGE_SIZE", 2), \
                mock.patch.object(history, "_get", side_effect=get):
            with self.assertRaises(history.HistoryError):
                history.previous_probe_outcomes(
                    {"GITHUB_TOKEN": "fixture", "GITHUB_REPOSITORY": "owner/repo",
                     "GITHUB_RUN_ID": "999"}, "staging")
        self.assertLessEqual(len(calls), 4)

    def test_page_budget_with_healthy_samples_stays_unknown_below_scan_bound(self):
        jobs_calls = []

        def healthy_skipped_jobs():
            return {"jobs": [{
                "name": history.JOB_NAMES["staging"], "steps": [
                    {"name": history.PROBE_STEPS["staging"], "conclusion": "success"},
                    {"name": history.ALERT_STEPS["staging"], "conclusion": "skipped"},
                ]}]}

        def get(path, _token):
            if "/jobs?" in path:
                jobs_calls.append(path)
                return healthy_skipped_jobs()
            page = int(parse_qs(urlparse(path).query)["page"][0])
            base = 100 - (page - 1) * 2
            return {"total_count": 100, "workflow_runs": [
                {"id": base, "run_number": base, "event": "workflow_dispatch"},
                {"id": base - 1, "run_number": base - 1, "event": "schedule"},
            ]}

        with mock.patch.object(history, "MAX_HISTORY_RUNS", 5), \
                mock.patch.object(history, "RUNS_PAGE_SIZE", 2), \
                mock.patch.object(history, "_get", side_effect=get):
            with self.assertRaises(history.HistoryError):
                history.previous_probe_outcomes(
                    {"GITHUB_TOKEN": "fixture", "GITHUB_REPOSITORY": "owner/repo",
                     "GITHUB_RUN_ID": "999"}, "staging")
        self.assertEqual(len(jobs_calls), 4)

    def test_cross_page_run_number_overlap_refuses_before_page_two_jobs(self):
        jobs_runs = []

        def row(run_id, number):
            return {"id": run_id, "run_number": number, "event": "schedule",
                    "status": "completed", "conclusion": "success"}

        pages = {1: [row(1000, 100), row(900, 90)],
                 2: [row(950, 95), row(800, 80)]}

        def get(path, _token):
            if "/jobs?" in path:
                jobs_runs.append(int(path.split("/runs/")[1].split("/")[0]))
                return {"jobs": []}
            page = int(parse_qs(urlparse(path).query)["page"][0])
            return {"total_count": 4, "workflow_runs": pages[page]}

        with mock.patch.object(history, "RUNS_PAGE_SIZE", 2), \
                mock.patch.object(history, "_get", side_effect=get):
            with self.assertRaises(history.HistoryError):
                history.previous_probe_outcomes(
                    {"GITHUB_TOKEN": "fixture", "GITHUB_REPOSITORY": "owner/repo",
                     "GITHUB_RUN_ID": "999"}, "staging")
        self.assertEqual(sorted(jobs_runs), [900, 1000])

    def test_optional_fields_are_validated_when_present(self):
        run = {"id": 100, "run_number": 1, "event": "schedule"}
        job = {"name": history.JOB_NAMES["staging"], "steps": [
            {"name": history.PROBE_STEPS["staging"], "conclusion": "success"}]}
        for target, field, bad in (
                ("run", "status", None), ("run", "conclusion", "unsupported"),
                ("job", "status", "in_progress"), ("job", "id", True),
                ("step", "number", 1.0), ("step", "status", [])):
            with self.subTest(target=target, field=field):
                row, item = copy.deepcopy(run), copy.deepcopy(job)
                {"run": row, "job": item, "step": item["steps"][0]}[target][field] = bad
                with mock.patch.object(history, "_get", return_value={"jobs": [item]}):
                    with self.assertRaises(history.HistoryError):
                        history._run_outcome("owner/repo", row, "staging", "fixture")

    def test_a_finished_job_left_in_progress_keeps_the_history_known(self):
        # GitHub shows run 52078201849 as completed for good, with one of its two
        # jobs at status "in_progress" and conclusion "success".
        healthy = [("success", "skipped")] * 3
        outage = [("failure", "skipped"), ("failure", "success"), ("failure", "skipped")]

        def decide(environment, stuck, newest_first: list[tuple[str, str]], stuck_conclusion):
            def job(name, probe, delivery, newest):
                ended = {"status": "completed", "conclusion": probe}
                if newest and name == stuck:
                    ended = {"status": "in_progress",
                             "conclusion": probe if stuck_conclusion else None}
                return {"name": history.JOB_NAMES[name], **ended, "steps": [
                    {"name": history.PROBE_STEPS[name], "conclusion": probe},
                    {"name": history.DECIDE_STEPS[name], "conclusion": "success"},
                    {"name": history.ALERT_STEPS[name], "conclusion": delivery}]}

            def get(path, _token):
                if "/jobs?" not in path:
                    return {"total_count": len(newest_first), "workflow_runs": [
                        {"id": number, "run_number": number, "event": "schedule",
                         "status": "completed", "conclusion": "success"}
                        for number in range(len(newest_first), 0, -1)]}
                number = int(path.split("/runs/")[1].split("/")[0])
                index = len(newest_first) - number
                return {"jobs": [job(name, *newest_first[index], index == 0)
                                 for name in history.JOB_NAMES]}

            with mock.patch.object(history, "_get", side_effect=get), \
                    mock.patch.object(alert, "open_issue_without_incident", return_value=False), \
                    redirect_stderr(io.StringIO()):
                return alert._decide(
                    {"PROBE_OUTCOME": "success", "GITHUB_TOKEN": "fixture",
                     "GITHUB_REPOSITORY": "owner/repo", "GITHUB_RUN_ID": "999"}, environment)

        for environment in history.JOB_NAMES:
            for stuck in history.JOB_NAMES:
                with self.subTest(environment=environment, stuck=stuck):
                    self.assertEqual(decide(environment, stuck, healthy, True), (None, True))
                    self.assertEqual(decide(environment, stuck, outage, True), ("recovery", True))
                    self.assertEqual(decide(environment, stuck, healthy, False), (None, False))

    def test_json_has_one_stdout_record_even_without_github_output(self):
        for run_id in ("123", "REMOTE_SENTINEL" * 500, "\n123", "１２３"):
            out, err = io.StringIO(), io.StringIO()
            with self.subTest(run_id_length=len(run_id)), \
                    mock.patch.dict(os.environ, {"PROBE_OUTCOME": "skipped",
                                                 "GITHUB_RUN_ID": run_id}, clear=True), \
                    mock.patch.object(alert, "previous_probe_outcomes",
                                      side_effect=AssertionError("no sample cannot read history")), \
                    redirect_stdout(out), redirect_stderr(err):
                result = alert.main(["--env", "staging", "--evidence", "absent",
                                     "--decide-only", "--json"])
            self.assertEqual(result, 1)
            receipt = json.loads(out.getvalue())
            self.assertEqual(receipt["run_id"], "123" if run_id == "123" else "unknown")
            self.assertEqual(receipt["code"], "no_probe_sample")
            self.assertIsNone(receipt["event"])
            self.assertIs(receipt["history_known"], False)
            self.assertEqual(receipt["next_action"], "none")
            self.assertEqual(len(out.getvalue().splitlines()), 1)
            self.assertLess(len(out.getvalue()), 512)
            self.assertIn("event=\n", err.getvalue())
            self.assertNotIn("REMOTE_SENTINEL", out.getvalue() + err.getvalue())

    def test_json_cannot_enable_post_or_dry_run(self):
        for flags in ([], ["--post-only"], ["--dry-run"], ["--decide-only", "--dry-run"]):
            with self.subTest(flags=flags), redirect_stderr(io.StringIO()), \
                    mock.patch.object(alert, "previous_probe_outcomes",
                                      side_effect=AssertionError("invalid modes cannot read history")):
                self.assertEqual(alert.main(["--env", "staging", "--evidence", "absent",
                                             "--json", *flags]), 2)


if __name__ == "__main__":
    unittest.main()
