import io
import subprocess
import unittest
from unittest.mock import patch

import report_tree_reuse as report


STAMP = "2026-12-04T13:29:28Z "
SHA = "a" * 40


def job(name, job_id, conclusion="success"):
    return {"name": name, "id": job_id, "conclusion": conclusion,
            "started_at": "2026-12-04T13:29:30Z", "completed_at": "2026-12-04T13:31:36Z"}


class TreeReuseReportTests(unittest.TestCase):
    def inspect(self, decision, verdict, *, event="push", extra=(), attempt=1):
        jobs = [job("job inputs changed", 1), job("ci-ok", 2), *extra]
        run = {"id": 42, "run_attempt": attempt, "event": event,
               "head_sha": SHA, "created_at": STAMP.strip()}
        with patch.object(report, "api", return_value={"total_count": len(jobs), "jobs": jobs}) as api:
            with patch.object(report, "job_log", side_effect=[decision, verdict]):
                result = report.inspect_run(run)
        api.assert_called_once_with(f"actions/runs/42/attempts/{attempt}/jobs?per_page=100", "24h")
        return result

    def test_exact_attestation_and_wall_clock(self):
        decision = STAMP + "mode: reuse=true full-suite=false tested-base= (event=push draft=unknown)"
        verdict = "\n".join(STAMP + text for text in (
            f"ci-ok attested by tree identity for {SHA}:", "- source-run-id: 123", "- source-run-attempt: 2"))
        row = self.inspect(decision, verdict, extra=[job("container smoke", 3), job("fuzz compile", 4, "skipped")])
        self.assertEqual(row["outcome"], "attested-hit")
        self.assertEqual(row["source"], {"run_id": 123, "attempt": 2})
        self.assertEqual(row["ci_ok_wall_ms"], 128000)
        self.assertEqual(row["runner_seconds"], 252)
        self.assertEqual(self.inspect(decision, verdict.replace(SHA, "b" * 40))["outcome"], "unknown")
        self.assertEqual(self.inspect(decision, "")["outcome"], "unknown")
        rerun = self.inspect(decision, verdict, attempt=2)
        self.assertEqual(rerun["outcome"], "attested-hit")
        self.assertIsNone(rerun["ci_ok_wall_ms"])

    def test_mismatch_and_daily_full_suite(self):
        full = [job(name, index) for index, name in enumerate(
            ["check", "coverage plan", "patch coverage", "coverage shard (0, sample)"], start=3)]
        mode = "mode: reuse=false full-suite=true tested-base= (event={} draft=unknown)"
        decision = "\n".join(STAMP + text for text in (
            "tree-reuse reuse=false", "tree-reuse reason=tree differs: main abc vs PR head def", mode.format("push")))
        row = self.inspect(decision, "", extra=full, attempt=2)
        self.assertEqual((row["outcome"], row["refusal"]), ("full-fallback", "tree-mismatch"))
        self.assertTrue(row["full_suite_passed"])
        self.assertFalse(self.inspect(decision, "", extra=full[:-1])["full_suite_passed"])
        daily = self.inspect(STAMP + mode.format("schedule"), "", event="schedule",
                             extra=[*full, job("rust tests", 7), job("rust nextest / rust nextest", 8)])
        self.assertEqual(daily["outcome"], "full-schedule")
        self.assertTrue(daily["full_suite_passed"] and daily["scheduled_extras_passed"])
        self.assertIsNone(daily["refusal"])

    def test_estimates_use_only_first_attempt_controls(self):
        def row(outcome, seconds, attempt=1, ci_ok_wall_ms=None):
            return {"outcome": outcome, "runner_seconds": seconds, "attempt": attempt,
                    "full_suite_passed": outcome == "full-fallback", "refusal": None,
                    "ci_ok_wall_ms": ci_ok_wall_ms}

        pushes = [row("full-fallback", 600), row("full-fallback", 720), row("full-fallback", 10, attempt=2),
                  row("attested-hit", 60, ci_ok_wall_ms=128000)]
        totals = report.summarize(pushes, 200)
        self.assertEqual(totals["full_control_p50_runner_seconds"], 660)
        self.assertEqual(totals["hit_ci_ok_p50_ms"], 128000)
        self.assertEqual(totals["estimated_avoided_runner_seconds"], 600)
        self.assertAlmostEqual(totals["estimated_monthly_list_usd"]["observed_push_rate"], 13.047)
        totals = report.summarize([*pushes, row("unknown", 0)], 200)
        self.assertIsNone(totals["estimated_monthly_list_usd"]["observed_push_rate"])

    def test_refusal_categories(self):
        examples = {
            "PR head lacks main's previous tip, so its run tested another merge tree": "base-not-ancestor",
            "source run has no full-suite marker for PR #123 at base before": "source-marker-missing",
            "`check` is carried over from an earlier attempt (partial re-run)": "source-partial-rerun",
            "`check` concluded 'failure' in the source run": "source-job-not-green",
            "lookup error fails closed: HTTPError: HTTP Error 500": "lookup-error",
            "source run has no id or attempt": "other-refusal",
        }
        for reason, expected in examples.items():
            with self.subTest(reason=reason):
                self.assertEqual(report.refusal(reason), expected)

    def test_api_retries_transient_error_and_keeps_expired_log_empty(self):
        outcomes = [subprocess.CompletedProcess([], 1, "", f"gh: response (HTTP {code})")
                    for code in (502, 410)]
        with patch.object(report.subprocess, "run", side_effect=outcomes) as run:
            with patch.object(report, "sleep") as sleep:
                self.assertEqual(report.api("actions/jobs/1/logs", "24h", log=True), "")
        self.assertEqual(run.call_count, 2)
        sleep.assert_called_once_with(1)

    def test_api_rejects_ambiguous_json(self):
        duplicate = subprocess.CompletedProcess([], 0, '{"total_count": 1, "total_count": 2}', "")
        with patch.object(report.subprocess, "run", return_value=duplicate):
            with self.assertRaisesRegex(ValueError, "duplicate JSON object key"):
                report.api("actions/runs", "2m")

    def test_cli_rejects_bad_cutoff_and_out_of_bound_limit(self):
        for flag, value in [("--until", "yesterday"), ("--until", "2026-02-31T00:00:00Z"), ("--limit", "101")]:
            with self.subTest(flag=flag, value=value):
                with patch.object(report.sys, "argv", ["report_tree_reuse.py", flag, value]):
                    with patch.object(report.sys, "stderr", io.StringIO()) as stderr:
                        with self.assertRaises(SystemExit) as exc:
                            report.main()
                self.assertEqual(exc.exception.code, 2)
                self.assertIn(f"{flag} must be", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
