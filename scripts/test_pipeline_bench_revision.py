import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/pipeline_bench_revision.sh"


class RevisionTests(unittest.TestCase):
    def setUp(self):
        scratch = os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR") or os.environ.get("PAPERCLIP_SCRATCH_DIR")
        self.directory = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, text=True).strip()

    def checkout(self):
        self.git("init", "-q")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "commit", "-q", "--allow-empty", "-m", "fixture")
        return self.git("rev-parse", "HEAD")

    def record(self, pr_head=None):
        env = os.environ.copy()
        env.pop("PR_HEAD_SHA", None)
        if pr_head is not None:
            env["PR_HEAD_SHA"] = pr_head
        return subprocess.run(["sh", str(SCRIPT)], cwd=self.root, env=env,
                              capture_output=True, text=True, check=False)

    def test_checkout_and_pr_head_are_distinct_receipts(self):
        source = self.checkout()
        pr_head = "a" * 40
        self.assertNotEqual(source, pr_head)
        result = self.record(pr_head)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "pipeline-benchmark-revision.txt").read_text(), source + "\n")
        self.assertEqual((self.root / "pipeline-benchmark-pr-head.txt").read_text(), pr_head + "\n")

    def test_non_pr_job_has_source_without_invented_pr_head(self):
        source = self.checkout()
        result = self.record()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "pipeline-benchmark-revision.txt").read_text(), source + "\n")
        self.assertEqual((self.root / "pipeline-benchmark-pr-head.txt").read_text(), "\n")

    def test_missing_checkout_fails_without_event_metadata_fallback(self):
        result = self.record("a" * 40)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.root / "pipeline-benchmark-revision.txt").read_text(), "")
        self.assertFalse((self.root / "pipeline-benchmark-pr-head.txt").exists())

    def job_blocks(self, workflow):
        jobs = workflow.split("\njobs:\n", 1)[1]
        headers = list(re.finditer(r"^  ([\w-]+):\n", jobs, re.MULTILINE))
        return {match.group(1): jobs[match.start():headers[index + 1].start()
                                   if index + 1 < len(headers) else len(jobs)]
                for index, match in enumerate(headers)}

    def assert_collector(self, workflow, job):
        jobs = self.job_blocks(workflow)
        self.assertIn(job, jobs)
        block = jobs[job]
        self.assertIn("    steps:\n", block, job)
        service = block.split("    steps:\n", 1)[0]
        self.assertIn("    services:\n", service, job)
        service = service.split("    services:\n", 1)[1]
        self.assertIn("POSTGRES_INITDB_ARGS:", service, job)
        self.assertIn("-c logging_collector=on -c log_destination=jsonlog", service, job)
        self.assertIn("-c log_rotation_age=0 -c log_rotation_size=0", service, job)
        if job == "benchmark":
            self.assertIn("-c autovacuum=off", service)
            self.assertIn("-c log_min_duration_statement=0", service)
        else:
            self.assertNotIn("-c autovacuum=off", service)
            self.assertNotIn("-c log_min_duration_statement=0", service)

    def test_benchmark_and_normal_sweeps_provide_disposable_log_collectors(self):
        for filename, job in [("pipeline-benchmark.yml", "benchmark"),
                              ("check.yml", "rust-tests"), ("check.yml", "coverage-shard"),
                              ("nightly.yml", "sweep-partition")]:
            workflow = (ROOT / ".github/workflows" / filename).read_text()
            with self.subTest(workflow=filename, job=job):
                self.assert_collector(workflow, job)

    def test_nightly_collectors_follow_guard_execution(self):
        workflow = (ROOT / ".github/workflows/nightly.yml").read_text()
        jobs = self.job_blocks(workflow)
        execution_jobs = [job for job, block in jobs.items()
                          if "    steps:\n" in block and any(
                              command in block.split("    steps:\n", 1)[1]
                              for command in ("nightly_partition.py run", "pipeline_integrity",
                                              "pipeline_durability"))]
        self.assertTrue(execution_jobs, "no nightly integrity guard execution lane found")
        for job in execution_jobs:
            with self.subTest(job=job):
                self.assert_collector(workflow, job)
        for job in ("sweep-plan", "sweep-guarded", "sweep-docs"):
            with self.subTest(nonexecuting_job=job):
                self.assertNotIn("POSTGRES_INITDB_ARGS", jobs[job])

    def test_nightly_collector_rejection_controls(self):
        workflow = (ROOT / ".github/workflows/nightly.yml").read_text()
        jobs = self.job_blocks(workflow)
        collector = (
            "          # Only the log-reader regression's connection enables completions.\n"
            "          POSTGRES_INITDB_ARGS: >-\n"
            "            -c logging_collector=on -c log_destination=jsonlog\n"
            "            -c log_rotation_age=0 -c log_rotation_size=0\n"
        )
        self.assertIn(collector, jobs["sweep-partition"])
        removed = workflow.replace(jobs["sweep-partition"],
                                   jobs["sweep-partition"].replace(collector, "", 1), 1)
        moved = removed.replace(jobs["sweep-guarded"], jobs["sweep-guarded"].replace(
            "          POSTGRES_HOST_AUTH_METHOD: trust\n",
            "          POSTGRES_HOST_AUTH_METHOD: trust\n" + collector, 1), 1)
        moved_partition = self.job_blocks(moved)["sweep-partition"]
        service = moved_partition.split("    services:\n", 1)[1].split("    steps:\n", 1)[0]
        no_service = moved.replace(moved_partition, moved_partition.replace(
            "    services:\n" + service, "", 1), 1)
        self.assertNotIn("    services:\n", self.job_blocks(no_service)["sweep-partition"])
        self.assertIn(collector, self.job_blocks(no_service)["sweep-guarded"])
        for name, candidate, job in [("removed", removed, "sweep-partition"),
                                     ("moved", moved, "sweep-partition"),
                                     ("later service", no_service, "sweep-partition"),
                                     ("aggregate", workflow, "sweep")]:
            with self.subTest(mutation=name), self.assertRaises(AssertionError):
                self.assert_collector(candidate, job)

    def test_pipeline_database_guards_run_without_ignored_test_opt_ins(self):
        durability = (ROOT / "crates/cutover/tests/pipeline_durability.rs").read_text()
        self.assertNotIn("#[ignore", durability)
        self.assertNotIn('"--ignored"', durability)
        integrity = (ROOT / "crates/testsupport/tests/pipeline_integrity.rs").read_text()
        self.assertNotIn("#[ignore", integrity)
        self.assertEqual(integrity.count("#[tokio::test]"), 3)
        workflow = (ROOT / ".github/workflows/check.yml").read_text()
        normal = workflow.split("  rust-tests:\n", 1)[1].split("  coverage-plan:\n", 1)[0]
        self.assertIn("TWO_TEST_DATABASE_URL:", normal)
        self.assertIn("cargo test --workspace --test '*'", normal)
        benchmark = (ROOT / ".github/workflows/pipeline-benchmark.yml").read_text()
        build = "cargo test -p two-bot-cutover --test pipeline_durability --locked --no-run"
        run = "timeout 120s cargo test -p two-bot-cutover --test pipeline_durability --locked -- --test-threads=1"
        self.assertIn(build, benchmark)
        self.assertIn(run, benchmark)
        self.assertLess(benchmark.index(build), benchmark.index(run))
        self.assertIn("cargo test -p two-bot-testsupport --test pipeline_integrity --locked", benchmark)

    def test_completion_log_processing_follows_historical_rss_sample(self):
        driver = (ROOT / "crates/discord/examples/pipeline_bench.rs").read_text()
        measure = driver.split("async fn measure(", 1)[1].split("#[tokio::main", 1)[0]
        peak = measure.index("let peak = peak_rss_mib()?;")
        # Keep all historical row/journal/checkpoint verification inside VmHWM.
        for operation in ("SELECT count(*) FROM events", "SELECT count(*) FROM members",
                          "SELECT count(*), count(DISTINCT e.id)",
                          'checkpoint.sequence == sequence'):
            self.assertLess(measure.index(operation), peak)
        # JSON buffering/decoding can be as large as the 64 MiB log budget.
        self.assertGreater(measure.index("completed_statement_profile("), peak)
        self.assertGreater(measure.index("server.verify(config.events(), statements, explicit_commits)?;"), peak)
        self.assertGreater(measure.index("server.verify_implicit(config.events(), statements, implicit_commits)?;"), peak)
        self.assertLess(peak, measure.index('"peak_rss_mib":peak'))

    def test_only_new_key_oracle_is_excluded_from_handler_latency(self):
        driver = (ROOT / "crates/discord/examples/pipeline_bench.rs").read_text()
        prepare = driver.split("fn prepare_dispatch(", 1)[1].split("#[derive(Default)]", 1)[0]
        before_oracle, after_oracle_start = prepare.split("let oracle_started = Instant::now();", 1)
        oracle, prepared = after_oracle_start.split("let oracle_elapsed = oracle_started.elapsed();", 1)
        self.assertEqual(oracle.strip(),
                         "expected.extend(batch.events.iter().map(two_bot_core::idempotency_key));")
        self.assertLess(before_oracle.index("let started = Instant::now();"),
                        before_oracle.index("pipeline.handle_at("))
        self.assertIn("let checkpoint = GatewaySession", before_oracle)
        self.assertIn("let batch = pipeline.handlers().store().take_batch();",
                      before_oracle)
        self.assertIn("PreparedDispatch {", prepared)
        self.assertIn("started,", prepared)
        self.assertIn("oracle_elapsed,", prepared)

        persist = driver.split("async fn persist(", 1)[1].split("fn prepare_dispatch(", 1)[0]
        persist = "".join(persist.split())
        self.assertLess(persist.index(
            "store.commit_dispatch_with_captures(&self.checkpoint,self.batch,None,None,&[]).await?;"),
            persist.index("self.started.elapsed().saturating_sub(self.oracle_elapsed).as_secs_f64()"))
        measure = driver.split("async fn measure(", 1)[1].split("#[tokio::main", 1)[0]
        self.assertIn("tokio::try_join!(replay, collect_dispatches(incoming, &store, queries))?", measure)
        self.assertIn('"handler_latency_us":percentiles(measured.latency)', measure)

    def test_workflow_runs_regressions_and_uploads_both_receipts(self):
        workflow = (ROOT / ".github/workflows/pipeline-benchmark.yml").read_text()
        self.assertIn("-p 'test*pipeline_bench*.py'", workflow)
        self.assertIn("PR_HEAD_SHA: ${{ github.event.pull_request.head.sha }}", workflow)
        self.assertIn("run: sh scripts/pipeline_bench_revision.sh", workflow)
        upload = workflow.split("- uses: actions/upload-artifact@", 1)[1]
        self.assertIn("            pipeline-benchmark-revision.txt\n", upload)
        self.assertIn("            pipeline-benchmark-pr-head.txt\n", upload)
        self.assertNotIn("github.event.pull_request.head.sha || github.sha", workflow)


if __name__ == "__main__":
    unittest.main()
