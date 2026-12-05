"""Offline pins for the required-check contract CONTRIBUTING states.

GitHub leaves a required check pending forever when the workflow that owns it
never starts (a `paths`/`branches` filter on the trigger), and counts a skipped
job as passing. Each required context must be exactly one job in an unfiltered
pull_request workflow. The single `ci-ok` aggregate must run, and fail, when
job selection or a required dependency fails.
"""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest
from unittest.mock import patch

import yaml

from runner_policy import expected_runner

ROOT = Path(__file__).resolve().parents[2]
REQUIRED = {"ci-ok", "gitleaks", "pr-lint"}
TRIGGER_FILTERS = {"paths", "paths-ignore", "branches", "branches-ignore"}
# Only the advisory image smoke and the aggregate itself sit outside ci-ok.
# The smoke's source-level exemption carries the reason; both selectors gate.
NOT_AGGREGATED = {"container", "ci-evidence", "ci-ok"}
AGGREGATORS = ("ci-ok",)
WEEKLY_EVENTS = "(github.event_name == 'schedule' || github.event_name == 'workflow_dispatch')"
# Weekly, or a PR that changes the nextest lane's own inputs.
NEXTEST_IF = ("needs.job-inputs.outputs.rust != 'false' && (github.event_name == 'schedule' "
              "|| github.event_name == 'workflow_dispatch' || needs.job-inputs.outputs.nextest == 'true')")
# job-inputs mode outputs: the harness sets these explicitly, never to `selected`.
MODE_DEFAULTS = {"REUSE": "false", "FULL_SUITE": "false", "WORKER_DRIFT_ONLY": "false"}
TREE_A = "a" * 40
RECORD = {"reuse": "true", "reason": "fixture", "source-sha": "b" * 40, "source-pr": "12",
          "source-run-id": "345", "source-run-attempt": "1", "main-tree": TREE_A, "source-tree": TREE_A}


def reuse_mode(**change):
    return {"EVENT_NAME": "push", "MAIN_SHA": "c" * 40, "REUSE": "true",
            "REUSE_RECORD": json.dumps(RECORD | change)}


VALID_REUSE = reuse_mode()


def load_workflows():
    return {path.name: yaml.load(path.read_text(), Loader=yaml.BaseLoader)
            for path in (ROOT / ".github/workflows").glob("*.y*ml")}


def documented_required_checks():
    line = next(line for line in (ROOT / "CONTRIBUTING.md").read_text().splitlines()
                if "are required checks on `main`" in line)
    return set(re.findall(r"`([^`]+)`", line.split("are required checks")[0]))


class RequiredChecksReportTests(unittest.TestCase):
    def setUp(self):
        self.workflows = load_workflows()

    def test_contributing_names_the_required_checks(self):
        self.assertEqual(documented_required_checks(), REQUIRED)

    def test_each_required_context_is_one_job_with_an_unfiltered_trigger(self):
        names = {}
        for name, workflow in self.workflows.items():
            for job_id, job in workflow["jobs"].items():
                names.setdefault(job.get("name", job_id), []).append(name)
        for context in sorted(REQUIRED):
            with self.subTest(context=context):
                self.assertEqual(len(names.get(context, [])), 1, f"{context}: needs exactly one job")
                workflow_name = names[context][0]
                trigger = (self.workflows[workflow_name].get("on") or {}).get("pull_request")
                self.assertIsNotNone(trigger, f"{workflow_name} must run on pull_request")
                filters = set(trigger) if isinstance(trigger, dict) else set()
                self.assertFalse(filters & TRIGGER_FILTERS,
                                 f"{workflow_name}: a filtered trigger leaves {context} pending")

    def test_lint_runs_and_fails_when_job_selection_fails(self):
        check = self.workflows["check.yml"]["jobs"]["check"]
        # Lint skips only on a verified tree-identical main push; a failed
        # selector leaves `reuse` empty, so lint still runs and fails.
        self.assertEqual(check["if"], "${{ !cancelled() && needs.job-inputs.outputs.reuse != 'true' "
                         "&& (github.event_name != 'pull_request' || needs.job-inputs.outputs.pr-gate == 'success') }}")
        self.assertIn("job-inputs", check["needs"])
        guard = next(step for step in check["steps"]
                     if step.get("name") == "require job inputs selection to pass")
        self.assertEqual(guard["if"], "needs.job-inputs.result != 'success'")
        self.assertEqual(guard["run"], "exit 1")

    def test_cheap_pr_gate_uses_latest_run_on_the_exact_head(self):
        jobs = self.workflows["check.yml"]["jobs"]
        step = jobs["job-inputs"]["steps"][0]
        self.assertEqual(step["id"], "pr_gate")
        self.assertEqual(step["if"], "github.event_name == 'pull_request'")
        self.assertEqual(jobs["job-inputs"]["outputs"]["pr-gate"], "${{ steps.pr_gate.outcome }}")
        self.assertIn("needs.job-inputs.outputs.pr-gate == 'success'", jobs["worker"]["if"])
        env = {
            "GITHUB_REPOSITORY": "TogetherWeOwn/two-bot-next",
            "PR_HEAD": "a" * 40, "PR_NUMBER": "42", "PR_BASE_REF": "main",
            "PR_HEAD_REPO": "fork/two-bot-next", "PR_HEAD_REF": "fix/topic",
        }
        supply = {
            "path": ".github/workflows/supply-chain.yml",
            "id": 1, "head_sha": env["PR_HEAD"], "head_branch": env["PR_HEAD_REF"],
            "head_repository": {"full_name": env["PR_HEAD_REPO"]},
            "event": "pull_request", "status": "completed", "conclusion": "success",
            "display_title": "PR gate #42 into main", "pull_requests": [],
        }
        standards = {**supply, "id": 2, "path": ".github/workflows/pr-standards-required.yml"}
        for update, passes in (
            ({}, True),
            ({"id": 3, "conclusion": "failure"}, False),
            ({"id": 3, "conclusion": "cancelled"}, False),
            ({"id": 3, "conclusion": "failure", "display_title": "PR gate #41 into main"}, True),
            ({"id": 3, "conclusion": "failure", "head_sha": "b" * 40}, True),
        ):
            with self.subTest(update=update), patch.dict(os.environ, env), patch("time.sleep"):
                payload = json.dumps({"workflow_runs": [supply, standards, {**supply, **update}]})
                with patch("subprocess.check_output", return_value=payload):
                    if passes:
                        exec(step["run"], {})
                    else:
                        with self.assertRaises(SystemExit):
                            exec(step["run"], {})

    def test_ci_ok_covers_selectors_and_path_filtered_jobs(self):
        agg = self.workflows["check.yml"]["jobs"]["ci-ok"]
        self.assertEqual(agg["name"], "ci-ok")
        self.assertIn("always()", agg["if"])
        for job in ("job-inputs", "container-inputs", "supply-chain", "check", "rust-tests",
                    "coverage-plan", "coverage-shard", "patch-coverage",
                    "ignored-db-stores", "ignored-db-runtime", "worker",
                    "parity-docs", "community-db",
                    "moderation-db", "fuzz-compile",
                    "nextest"):
            self.assertIn(job, agg["needs"], job)
        # Advisory image smoke remains off the image-build critical path.
        self.assertNotIn("container", agg["needs"])
        self.assertEqual(agg["runs-on"], expected_runner("check.yml", "ci-ok"))
        body = "\n".join(step.get("run", "") for step in agg["steps"])
        for marker in ("JOB_INPUTS_RESULT", "CONTAINER_INPUTS_RESULT", "SUPPLY_CHAIN_RESULT",
                       "CHECK_RESULT", "WORKER_RESULT", "PARITY_DOCS_RESULT",
                       "COMMUNITY_DB_RESULT",
                       "MODERATION_DB_RESULT", "RUST_TESTS_RESULT",
                       "COVERAGE_PLAN_RESULT", "COVERAGE_SHARD_RESULT",
                       "PATCH_COVERAGE_RESULT",
                       "IGNORED_DB_STORES_RESULT", "IGNORED_DB_RUNTIME_RESULT",
                       "FUZZ_COMPILE_RESULT", "NEXTEST_RESULT"):
            self.assertIn(marker, body, marker)

    def test_legacy_duplicate_aggregate_is_removed(self):
        self.assertNotIn("required-checks", self.workflows["check.yml"]["jobs"])

    def test_advisory_container_smoke_has_an_exemption_reason(self):
        source = (ROOT / ".github/workflows/check.yml").read_text()
        block = re.search(r"(?ms)^  container:\n(.*?)(?=^  [a-z][a-z-]*:|\Z)", source)[1]
        self.assertRegex(block, r"(?m)^    # ci-ok: exempt \S.+")

    def test_fuzz_compile_is_required_with_bounded_seed_replay(self):
        workflow = self.workflows["check.yml"]
        job = workflow["jobs"]["fuzz-compile"]
        self.assertEqual(job.get("name"), "fuzz compile")
        self.assertEqual(job.get("permissions"), {"contents": "read"})
        self.assertIn("job-inputs", job.get("needs", []))
        self.assertEqual(job.get("if"), "needs.job-inputs.outputs.fuzz != 'false'")
        self.assertEqual(job.get("runs-on"), expected_runner("check.yml", "fuzz-compile"))
        self.assertEqual(job.get("env", {}).get("CARGO_PROFILE_RELEASE_OPT_LEVEL"), "1")
        text = str(job)
        install = [step for step in job.get("steps", [])
                   if re.search(r"\bcargo\s+install\b[^\n]*\bcargo-fuzz\b", step.get("run", ""))]
        self.assertEqual(len(install), 1)
        self.assertEqual(install[0].get("run"), "cargo install cargo-fuzz --version 0.13.2 --locked")
        self.assertNotIn("SCCACHE_RECACHE", text)
        self.assertNotIn("--zero-stats", text)
        self.assertIn("nightly-2026-10-01", text)
        self.assertNotIn("max_total_time", text)

        # Separate workspace: compilation and the bounded replay are distinct steps in fuzz/.
        build = [step for step in job.get("steps", []) if "fuzz build" in str(step.get("run", ""))]
        self.assertEqual(len(build), 1)
        self.assertEqual(build[0].get("working-directory"), "fuzz")
        self.assertEqual(build[0].get("run"), "cargo +nightly-2026-10-01 fuzz build")
        targets = ("eventsub_delivery", "helix_token", "custom_command_template", "fb_page_events",
                   "database_url", "feeds_http", "self_role_custom_id", "helix_subscription_listing")
        fuzz_runs = [step for step in job.get("steps", [])
                     if "fuzz run" in step.get("run", "")]
        self.assertEqual(len(fuzz_runs), len(targets))
        for target, replay in zip(targets, fuzz_runs):
            with self.subTest(target=target):
                self.assertEqual(replay.get("working-directory"), "fuzz")
                self.assertIsNot(replay, build[0])
                self.assertEqual(
                    replay.get("run"),
                    f"cargo +nightly-2026-10-01 fuzz run {target} -- -runs=0 -timeout=10 -rss_limit_mb=2048",
                )

                # Each bounded replay executes its committed target and seeds.
                self.assertTrue((ROOT / f"fuzz/fuzz_targets/{target}.rs").is_file())
                corpus = ROOT / "fuzz/corpus" / target
                self.assertTrue(corpus.is_dir())
                self.assertTrue(any(seed.is_file() for seed in corpus.iterdir()))

        # Pinned dependencies: the committed fuzz/Cargo.lock is the gate's
        # version inventory. `--locked` fails the required job instead of
        # silently resolving fresh crates.io versions on every run.
        fetch = [step for step in job.get("steps", []) if "fetch --locked" in str(step.get("run", ""))]
        self.assertEqual(len(fetch), 1)
        self.assertEqual(fetch[0].get("working-directory"), "fuzz")
        self.assertEqual(fetch[0].get("run"), "cargo +nightly-2026-10-01 fetch --locked")
        agg = workflow["jobs"]["ci-ok"]
        self.assertIn("fuzz-compile", agg["needs"])
        self.assertIn("FUZZ_COMPILE_RESULT", "\n".join(step.get("run", "") for step in agg["steps"]))

    def test_fuzz_compiler_cache_is_scoped_and_advisory(self):
        job = self.workflows["check.yml"]["jobs"]["fuzz-compile"]
        steps = job["steps"]
        by_name = {step.get("name"): step for step in steps}
        start = by_name["Start fuzz compiler cache"]
        probe = by_name["Check fuzz compiler cache availability"]
        restore = by_name["Restore cargo cache"]
        enable = by_name["Enable fuzz compiler cache"]
        install = by_name["Install pinned cargo-fuzz"]
        compile_step = by_name["Compile-only fuzz build (no execution)"]
        self.assertNotIn("RUSTC_WRAPPER", job["env"])
        self.assertEqual(start["if"], "needs.job-inputs.outputs.trusted-cache == 'true'")
        self.assertEqual(start["continue-on-error"], "true")
        self.assertEqual(probe["if"], "steps.fuzz_cache.outcome == 'success'")
        self.assertIn('if timeout 30s sccache "$stable_rustc" --print cfg', probe["run"])
        self.assertIn('timeout 30s sccache "$nightly_rustc" --print cfg', probe["run"])
        self.assertEqual(restore["if"], start["if"])
        self.assertEqual(restore["continue-on-error"], "true")
        self.assertEqual(restore["with"]["cache-bin"],
                         "${{ steps.fuzz_cache_ready.outputs.enabled == 'true' }}")
        self.assertEqual(restore["with"]["cache-targets"], "false")
        self.assertEqual(restore["with"]["save-if"], "${{ github.event_name == 'push' }}")
        self.assertEqual(enable["if"], "steps.fuzz_cache_ready.outputs.enabled == 'true'")
        self.assertIn("RUSTC_WRAPPER=sccache", enable["run"])
        self.assertIn("SCCACHE_IGNORE_SERVER_IO_ERROR=1", enable["run"])
        self.assertNotIn("if", install)
        self.assertNotIn("continue-on-error", install)
        self.assertNotIn("if", compile_step)
        self.assertNotIn("continue-on-error", compile_step)
        self.assertLess(steps.index(start), steps.index(probe))
        self.assertLess(steps.index(probe), steps.index(restore))
        self.assertLess(steps.index(restore), steps.index(enable))
        self.assertLess(steps.index(enable), steps.index(install))
        self.assertLess(steps.index(install), steps.index(compile_step))

    def test_fuzz_cache_probe_requires_both_compilers(self):
        steps = self.workflows["check.yml"]["jobs"]["fuzz-compile"]["steps"]
        probe = next(step for step in steps if step.get("id") == "fuzz_cache_ready")
        stub = textwrap.dedent("""\
            rustup() {
                case "$*" in
                    "which rustc") echo stable ;;
                    "which --toolchain nightly-2026-10-01 rustc") echo nightly ;;
                    *) return 2 ;;
                esac
            }
            sccache() {
                test "$*" != "$UNAVAILABLE --print cfg"
            }
            timeout() {
                test "$1" = 30s || return 2
                shift
                "$@"
            }
            """)
        for unavailable in ("", "stable", "nightly"):
            with self.subTest(unavailable=unavailable), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "output"
                output.touch()
                run = subprocess.run(
                    ["bash", "-c", stub + probe["run"]],
                    env={**os.environ, "GITHUB_OUTPUT": str(output), "UNAVAILABLE": unavailable},
                    capture_output=True, text=True, timeout=5,
                )
                self.assertEqual(run.returncode, 0, run.stderr)
                self.assertEqual(output.read_text(), "" if unavailable else "enabled=true\n")
                if unavailable:
                    self.assertIn("will compile without sccache", run.stdout)

    def test_database_url_fuzz_replay_uses_runtime_sqlx_parser(self):
        def parser_versions(lockfile):
            packages = tomllib.loads((ROOT / lockfile).read_text())["package"]
            return {name: {entry["version"] for entry in packages if entry["name"] == name}
                    for name in ("sqlx-core", "sqlx-postgres")}

        runtime = parser_versions("Cargo.lock")
        for name, versions in runtime.items():
            self.assertEqual(len(versions), 1, name)
        self.assertEqual(parser_versions("fuzz/Cargo.lock"), runtime)

    def test_ignored_db_runtime_has_bounded_time(self):
        job = self.workflows["check.yml"]["jobs"]["ignored-db-runtime"]
        self.assertEqual(str(job.get("timeout-minutes")), "30")
        # The 60 s lifecycle budget must not include compiling the binary.
        runs = [step.get("run", "") for step in job["steps"]]
        timed = runs.index("timeout 60s cargo test -p two-bot --locked --test alive -- --ignored --nocapture")
        self.assertEqual(runs[timed - 1], "cargo test -p two-bot --locked --test alive --no-run")

    def test_ignored_db_runtime_routes_claimed_ignored_tests(self):
        # These two filters are the only required-lane coverage for eleven
        # ignored tests. Cargo exits 0 when a filter matches nothing, so pin
        # step presence, the exact run lines (a one-character typo would
        # silently unroute the tests) and the frontier's guarded URL.
        job = self.workflows["check.yml"]["jobs"]["ignored-db-runtime"]
        evidence = [step for step in job.get("steps", [])
                    if step.get("name") == "containment evidence acceptance (mock Discord and CI service only)"]
        self.assertEqual(len(evidence), 1)
        self.assertEqual(
            evidence[0].get("run"),
            "cargo test -p two-bot --locked --lib --bins containment_runtime_evidence_ -- --include-ignored",
        )
        frontier = [step for step in job.get("steps", [])
                    if step.get("name") == "ops backfill frontier acceptance (CI service only)"]
        self.assertEqual(len(frontier), 1)
        self.assertEqual(
            frontier[0].get("env", {}).get("TWO_TEST_DATABASE_URL"),
            "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci",
        )
        self.assertEqual(
            frontier[0].get("run"),
            "cargo test -p two-bot --locked --lib --bins configured_database_reports_seeded_family_frontier -- --include-ignored",
        )

        # Each filter substring must still match its ignored test fns in the
        # source tree: a renamed test would otherwise keep every gate green
        # while the required lane runs an empty filter.
        sources = [path.read_text(encoding="utf-8", errors="replace")
                   for path in (ROOT / "crates").rglob("*.rs")]
        evidence_fns = [name for body in sources
                        for name in re.findall(r"fn (containment_runtime_evidence_\w+)", body)]
        self.assertEqual(len(evidence_fns), 10, sorted(set(evidence_fns)))
        frontier_fns = [name for body in sources
                        for name in re.findall(r"fn (configured_database_reports_seeded_family_frontier)\b", body)]
        self.assertEqual(frontier_fns, ["configured_database_reports_seeded_family_frontier"])

    def test_no_rust_source_gates_on_coverage(self):
        # llvm-cov sets `cfg(coverage)`; a gate on it could drop tests from the
        # instrumented sweeps that replaced the plain ignored-db runs.
        cfg = re.compile(r"\bcfg(?:_attr)?!?\s*(\((?:[^()]|\((?:[^()]|\([^()]*\))*\))*\))")
        gated = [str(path) for path in [*ROOT.glob("crates/**/*.rs"), *ROOT.glob("src/**/*.rs")]
                 for match in cfg.finditer(path.read_text(errors="replace"))
                 if re.search(r"\bcoverage", match.group(1))]
        self.assertEqual(gated, [])
        self.assertTrue(cfg.search("#![cfg(all(\n    not(coverage)))]"))

    def test_gating_ignored_sweep_routes_claimed_ignored_tests(self):
        # The coverage `sweep-ignored` leg is the only required run of these
        # eleven ignored tests: it must gate, run on every Rust run, use the
        # frontier's guarded URL and skip none of them.
        job = self.workflows["check.yml"]["jobs"]["coverage-shard"]
        [step] = [step for step in job["steps"]
                  if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"]
        self.assertEqual(step["env"]["TWO_TEST_DATABASE_URL"],
                         "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci")
        block = step["run"].split("if selected sweep-ignored; then\n", 1)[1].split("\n          fi\n", 1)[0]
        sweep = re.sub(r"\\\n\s*", "", block).strip()
        self.assertTrue(sweep.startswith('test_run "$COV" llvm-cov --workspace --lib --bins --tests'), sweep)
        self.assertIn("--no-fail-fast", sweep)
        self.assertNotIn("--ignore-run-fail", sweep)
        self.assertIn("-- --ignored --test-threads=1", sweep)
        # Run the whole legs step on an ignored-only shard with stubbed tools: a
        # failing sweep must still write LCOV and then fail the step.
        with tempfile.TemporaryDirectory() as temp:
            for name, body in (("rustup", ""), ("curl", ""), ("sha256sum", "cat >/dev/null"),
                               ("tar", 'cp "$COV_STUB" "$RUNNER_TEMP/cargo-llvm-cov"'),
                               ("cov", '[[ "$*" != *--output-path* ]] || echo SF:x > "${@: -1}"\n'
                                       '[[ -z "$FAIL" || "$*" != *"--workspace --lib"*"-- --ignored"* ]]')):
                Path(temp, name).write_text(f"#!/bin/bash\n{body}\n")
                Path(temp, name).chmod(0o755)
            for fail, code in (("", 0), ("1", 1)):
                run = subprocess.run(["bash", "-c", step["run"]], capture_output=True, text=True, timeout=60,
                                     env=dict(os.environ, PATH=f"{temp}:{os.environ['PATH']}", FAIL=fail,
                                              COV_STUB=f"{temp}/cov", RUNNER_TEMP=temp, GITHUB_WORKSPACE=temp,
                                              SHARD_LEGS="sweep-ignored", SHARD_INDEX="1",
                                              PAPERCLIP_RUN_SCRATCH_DIR=f"{temp}/scratch"))
                self.assertEqual(run.returncode, code, run.stderr)
                self.assertTrue(Path(temp, "lcov-shard-1.info").read_text())
        planner = (ROOT / "scripts/ci/plan-coverage-shards.py").read_text()
        self.assertIn('SWEEP_LEGS = ["sweep-nonignored", "sweep-ignored"]', planner)
        skips = re.findall(r"--skip (\S+)", sweep)
        # libtest skips a test whose full path contains the filter.
        evidence = re.findall(r"fn (containment_runtime_evidence_\w+)", "\n".join(
            path.read_text(errors="replace") for path in (ROOT / "crates").rglob("*.rs")))
        for path in ["ops_backfill::tests::configured_database_reports_seeded_family_frontier",
                     *(f"containment_runtime_evidence_tests::{name}" for name in evidence)]:
            self.assertFalse([skip for skip in skips if skip in path], path)

        # Each filter substring must still match its ignored test fns in the
        # source tree: a renamed test would otherwise keep every gate green
        # while the required lane runs an empty filter.
        sources = [path.read_text(encoding="utf-8", errors="replace")
                   for path in (ROOT / "crates").rglob("*.rs")]
        evidence_fns = [name for body in sources
                        for name in re.findall(r"fn (containment_runtime_evidence_\w+)", body)]
        self.assertEqual(len(evidence_fns), 10, sorted(set(evidence_fns)))
        frontier_fns = [name for body in sources
                        for name in re.findall(r"fn (configured_database_reports_seeded_family_frontier)\b", body)]
        self.assertEqual(frontier_fns, ["configured_database_reports_seeded_family_frontier"])

    def test_nextest_is_required_and_rust_gated(self):
        job = self.workflows["check.yml"]["jobs"]["nextest"]
        self.assertEqual(job.get("name"), "rust nextest")
        self.assertEqual(job.get("permissions"), {"contents": "read"})
        self.assertIn("job-inputs", job.get("needs", []))
        self.assertEqual(job.get("if"), NEXTEST_IF)
        self.assertEqual(job.get("uses"), "./.github/workflows/reusable-rust-nextest.yml")
        self.assertNotIn("schedule", self.workflows["check.yml"].get("on", {}).get("pull_request", {}))
        agg = self.workflows["check.yml"]["jobs"]["ci-ok"]
        self.assertIn("nextest", agg["needs"])
        self.assertIn("NEXTEST_RESULT", "\n".join(step.get("run", "") for step in agg["steps"]))

    def test_plain_test_lanes_run_weekly_and_coverage_gates_every_head(self):
        jobs = self.workflows["check.yml"]["jobs"]
        self.assertEqual(
            jobs["rust-tests"]["if"],
            f"needs.job-inputs.outputs.rust != 'false' && {WEEKLY_EVENTS}")
        self.assertEqual(jobs["nextest"]["if"], NEXTEST_IF)
        _, env, _ = self.aggregator("ci-ok")
        self.assertEqual(
            env["PLAIN_TESTS_SELECTED"],
            f"${{{{ needs.job-inputs.outputs.rust != 'false' && {WEEKLY_EVENTS} }}}}")
        self.assertEqual(env["NEXTEST_SELECTED"], f"${{{{ {NEXTEST_IF} }}}}")
        plain = {"rust-tests": "skipped", "nextest": "skipped"}
        for weekly, expected in (("false", 0), ("true", 1)):
            with self.subTest(weekly=weekly):
                self.assertEqual(self.run_aggregator("ci-ok", plain, plain_tests=weekly), expected)
        self.assertEqual(self.run_aggregator("ci-ok", {}, nextest_output=""), 1)
        for nextest, expected in (("false", 0), ("true", 1)):
            with self.subTest(nextest=nextest):
                self.assertEqual(self.run_aggregator("ci-ok", {"nextest": "skipped"},
                                                     plain_tests="false", nextest=nextest), expected)
        for result in ("failure", "cancelled"):
            self.assertEqual(self.run_aggregator("ci-ok", {"rust-tests": result}, plain_tests="false"), 1)

    def test_db_compatibility_is_a_read_only_pr_gate(self):
        jobs = self.workflows["check.yml"]["jobs"]
        job = jobs["db-compatibility"]
        self.assertEqual(job["if"], "github.event_name == 'pull_request' && needs.job-inputs.outputs.db-compat != 'false'")
        self.assertEqual(job["permissions"], {"contents": "read"})
        self.assertNotIn("environment", job)
        self.assertNotIn("ports", job["services"]["agent-testdb"])
        self.assertNotIn("secrets.", str(job))
        checkout = job["steps"][0]["with"]
        self.assertEqual(checkout["ref"], "${{ github.sha }}")
        self.assertEqual(checkout["persist-credentials"], "false")
        self.assertEqual(self.run_aggregator("ci-ok", {"db-compatibility": "skipped"}, selected=""), 1)

    def aggregator(self, name):
        job = self.workflows["check.yml"]["jobs"][name]
        step = next(step for step in job["steps"] if "python3 -" in step.get("run", ""))
        script = textwrap.dedent(step["run"].split("<<'PY'\n", 1)[1].rsplit("PY", 1)[0])
        return job, step["env"], script

    def test_every_job_is_aggregated_or_explicitly_exempt(self):
        # A job missing from ci-ok is a false gate: its failure would never
        # turn the required verdict red.
        jobs = set(self.workflows["check.yml"]["jobs"])
        for name in AGGREGATORS:
            job, env, script = self.aggregator(name)
            with self.subTest(aggregator=name):
                missing = jobs - set(job["needs"]) - NOT_AGGREGATED
                self.assertEqual(missing, set(), f"{name} does not need {sorted(missing)}")
                for needed in set(job["needs"]):
                    consumed = [key for key, value in env.items()
                                if value == "${{ needs.%s.result }}" % needed]
                    self.assertEqual(len(consumed), 1, f"{name}: {needed} result is not mapped into the gate")
                    self.assertIn(consumed[0], script, f"{name}: {needed} result is mapped but never read")

    def run_aggregator(self, name, results, selected="true", plain_tests=None, nextest=None,
                       nextest_output=None, mode=None):
        return self.aggregate(name, results, selected, plain_tests, mode, nextest, nextest_output)[0]

    def aggregate(self, name, results, selected="true", plain_tests=None, mode=None, nextest=None,
                  nextest_output=None):
        _, env, script = self.aggregator(name)
        environ = {key: "" for key in env}
        for key, value in env.items():
            needed = re.search(r"needs\.([a-z-]+)\.result", value)
            if needed:
                environ[key] = results.get(needed[1], "success")
            elif key.startswith("REUSE") or key in MODE_DEFAULTS:
                environ[key] = MODE_DEFAULTS.get(key, "")
            elif value.startswith("${{ needs.job-inputs.outputs."):
                environ[key] = selected
        if plain_tests is not None:
            environ["PLAIN_TESTS_SELECTED"] = environ["NEXTEST_SELECTED"] = plain_tests
        if nextest is not None:
            environ["NEXTEST_SELECTED"] = nextest
        if nextest_output is not None:
            environ["NEXTEST_OUTPUT"] = nextest_output
        environ["JOB_INPUTS_RESULT"] = results.get("job-inputs", "success")
        environ.update(mode or {})
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "output"
            output.write_text("")
            environ["GITHUB_OUTPUT"] = str(output)
            environ["GITHUB_STEP_SUMMARY"] = str(Path(tmp) / "summary")
            run = subprocess.run([sys.executable, "-c", script], env={**os.environ, **environ},
                                 capture_output=True, text=True)
            outputs = dict(line.split("=", 1) for line in output.read_text().splitlines())
        return run.returncode, outputs, run.stdout

    REUSE_SKIPPED = {job: "skipped" for job in (
        "rust-tests", "coverage-plan", "coverage-shard", "patch-coverage", "ignored-db-stores",
        "coverage-build", "coverage-archive-shard",
        "ignored-db-runtime", "self-role-store", "community-db", "tickets-postgres",
        "moderation-db", "parity-docs", "supply-chain", "fuzz-compile", "nextest",
        "db-compatibility", "check", "audio-receive")}

    def test_reuse_attests_only_a_main_push_with_a_complete_tree_record(self):
        # The happy path: every lane and lint skipped, the record names the
        # source commit, run and both (equal) trees, and ci-ok prints them.
        code, _, stdout = self.aggregate("ci-ok", self.REUSE_SKIPPED, selected="false", mode=VALID_REUSE)
        self.assertEqual(code, 0, stdout)
        for value in ("b" * 40, TREE_A, "source-run-id: 345", "source-pr: 12"):
            self.assertIn(value, stdout)
        broken = {
            "pull request event": VALID_REUSE | {"EVENT_NAME": "pull_request"},
            "trees differ": reuse_mode(**{"source-tree": "d" * 40}),
            "missing source": reuse_mode(**{"source-sha": ""}),
            "short tree": reuse_mode(**{"main-tree": "a" * 7, "source-tree": "a" * 7}),
            "run id": reuse_mode(**{"source-run-id": "latest"}),
            "attempt": reuse_mode(**{"source-run-attempt": ""}),
            "lookup said no": reuse_mode(reuse="false"),
            "no record": VALID_REUSE | {"REUSE_RECORD": "{}"},
            "bad json": VALID_REUSE | {"REUSE_RECORD": "{"},
            "invalid reuse flag": VALID_REUSE | {"REUSE": "yes"},
        }
        for label, mode in broken.items():
            with self.subTest(case=label):
                self.assertEqual(self.run_aggregator(
                    "ci-ok", self.REUSE_SKIPPED, selected="false", mode=mode), 1)
        # Reuse never excuses a lane or gate that actually failed or vanished.
        for job, result in (("check", "failure"), ("check", "cancelled"), ("worker", "skipped"),
                            ("container-inputs", "skipped"), ("supply-chain", "failure"),
                            ("job-inputs", "failure")):
            with self.subTest(job=job, result=result):
                self.assertEqual(self.run_aggregator(
                    "ci-ok", {**self.REUSE_SKIPPED, job: result}, selected="false", mode=VALID_REUSE), 1)
        # Without a reuse record a skipped lint is still a failure.
        self.assertEqual(self.run_aggregator("ci-ok", self.REUSE_SKIPPED, selected="false"), 1)

    def test_full_attest_marks_only_a_ready_pr_head_that_ran_every_lane(self):
        ready = {"EVENT_NAME": "pull_request", "FULL_SUITE": "true", "COVERAGE_WIDENED": "true"}
        plain = {"rust-tests": "skipped", "nextest": "skipped"}
        code, outputs, _ = self.aggregate("ci-ok", plain, plain_tests="false", mode=ready)
        self.assertEqual((code, outputs.get("full-attest")), (0, "true"))
        for label, mode, results, selected in (
            ("draft head", {**ready, "FULL_SUITE": "false"}, plain, "true"),
            ("Worker drift only", {**ready, "WORKER_DRIFT_ONLY": "true"}, plain, "true"),
            ("affected coverage", {**ready, "COVERAGE_WIDENED": "false"}, plain, "true"),
            ("main push", {**ready, "EVENT_NAME": "push"}, plain, "true"),
            ("deselected lane", ready, {**plain, "fuzz-compile": "skipped"}, "false"),
        ):
            with self.subTest(case=label):
                code, outputs, _ = self.aggregate("ci-ok", results, selected=selected,
                                                  plain_tests="false", mode=mode)
                self.assertEqual(outputs.get("full-attest"), "false")
        job = self.workflows["check.yml"]["jobs"]["ci-ok"]
        marker = next(step for step in job["steps"]
                      if step.get("name", "").startswith("Attest full required suite for tree reuse"))
        self.assertEqual(marker["if"], "steps.aggregate.outputs.full-attest == 'true'")
        self.assertEqual(job["steps"][0]["id"], "aggregate")
        sys.path.insert(0, str(ROOT / "scripts/ci"))
        try:
            import tree_reuse
        finally:
            sys.path.pop(0)
        # The lookup matches this name with the merged PR and main's previous tip.
        self.assertEqual(marker["name"], f"{tree_reuse.MARKER_STEP} (PR ${{{{ github.event.pull_request.number }}}}"
                         " base ${{ needs.job-inputs.outputs.tested-base }})")

    def test_reuse_lookup_and_full_selection_wiring(self):
        jobs = self.workflows["check.yml"]["jobs"]
        steps = {step.get("id"): step for step in jobs["job-inputs"]["steps"]}
        lookup = steps["reuse"]
        self.assertEqual(lookup["if"], "github.event_name == 'push' && github.ref == 'refs/heads/main'")
        # A crashed lookup is a full suite, never a red required check.
        self.assertEqual(lookup["continue-on-error"], "true")
        self.assertIn("scripts/ci/tree_reuse.py", lookup["run"])
        self.assertEqual(steps["mode"]["env"]["REUSE_OK"],
                         "${{ steps.reuse.outcome == 'success' && steps.reuse.outputs.reuse == 'true' }}")
        self.assertEqual(steps["mode"]["env"]["PR_DRAFT"], "${{ github.event.pull_request.draft }}")
        self.assertEqual(steps["select"]["env"]["REUSE"], "${{ steps.mode.outputs.reuse }}")
        self.assertEqual(steps["select"]["env"]["FULL_SUITE"], "${{ steps.mode.outputs.full-suite }}")
        order = [step.get("id") for step in jobs["job-inputs"]["steps"]]
        self.assertLess(order.index("reuse"), order.index("mode"))
        self.assertLess(order.index("mode"), order.index("select"))
        outputs = jobs["job-inputs"]["outputs"]
        self.assertEqual(outputs["reuse"], "${{ steps.mode.outputs.reuse }}")
        self.assertEqual(outputs["full-suite"], "${{ steps.select.outputs.full-suite }}")
        plan = next(step for step in jobs["coverage-plan"]["steps"] if step.get("id") == "plan")
        self.assertEqual(plan["env"]["PLAN_FULL"], "${{ needs.job-inputs.outputs.full-suite }}")
        self.assertIn('"${full[@]}"', plan["run"])

    def test_mode_step_grants_full_suite_only_to_a_ready_up_to_date_pr(self):
        step = next(step for step in self.workflows["check.yml"]["jobs"]["job-inputs"]["steps"]
                    if step.get("id") == "mode")
        self.assertNotIn("${{", step["run"])
        head, merge = "b" * 40, "c" * 40
        # Shim git: the head and merge trees are equal unless the merge ref
        # brings in base commits the head lacks ("behind"), or git fails.
        for event, draft, reuse_ok, trees, expected in (
            ("pull_request", "false", "false", "same", ("false", "true")),
            ("pull_request", "false", "false", "behind", ("false", "false")),
            ("pull_request", "false", "false", "error", ("false", "false")),
            ("pull_request", "true", "false", "same", ("false", "false")),
            ("pull_request", "", "false", "same", ("false", "false")),
            ("pull_request", "false", "true", "same", ("false", "true")),
            ("push", "", "true", "same", ("true", "false")),
            ("push", "", "false", "same", ("false", "true")),
            ("schedule", "", "true", "same", ("false", "true")),
        ):
            shim = ("git() {\n"
                    f"  [ \"$1 $2 $3\" = 'rev-parse --verify --quiet' ] || return 2\n"
                    f"  [ {trees} = error ] && return 1\n"
                    f"  [ \"$4\" = '{merge}^1' ] && {{ echo {'a' * 40}; return; }}\n"
                    f"  [ \"$4\" = '{head}^{{tree}}' ] && {{ echo tree-head; return; }}\n"
                    f"  [ {trees} = same ] && echo tree-head || echo tree-merge\n"
                    "}\n")
            with self.subTest(event=event, draft=draft, reuse_ok=reuse_ok, trees=trees), \
                    tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "output"
                proc = subprocess.run(
                    ["bash", "-e", "-c", shim + step["run"]],
                    env={"PATH": os.defpath, "EVENT_NAME": event, "PR_DRAFT": draft,
                         "REUSE_OK": reuse_ok, "HEAD_SHA": head, "MERGE_SHA": merge,
                         "GITHUB_OUTPUT": str(output)},
                    capture_output=True, text=True, timeout=5)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                values = dict(line.split("=", 1) for line in output.read_text().splitlines())
                self.assertEqual((values["reuse"], values["full-suite"]), expected)
                self.assertEqual(values["tested-base"],
                                 "a" * 40 if expected[1] == "true" and event == "pull_request" else "")

    def test_aggregators_reject_a_failed_cancelled_or_unexpectedly_skipped_job(self):
        needed = set(self.workflows["check.yml"]["jobs"]["ci-ok"]["needs"]) - {"job-inputs"}
        for name in AGGREGATORS:
            self.assertEqual(self.run_aggregator(name, {}), 0, f"{name}: all green")
            for job in sorted(needed):
                for result in ("failure", "cancelled", "skipped", ""):
                    with self.subTest(aggregator=name, job=job, result=result):
                        self.assertEqual(self.run_aggregator(name, {job: result}, selected="true"), 1)
            with self.subTest(aggregator=name, job="job-inputs"):
                self.assertEqual(self.run_aggregator(name, {"job-inputs": "failure"}), 1)

    def test_evidence_refuses_cancelled_coverage_upstream(self):
        jobs = self.workflows["check.yml"]["jobs"]
        evidence = jobs["ci-evidence"]
        self.assertIn("github.workflow_ref != ''", evidence["if"])
        self.assertEqual(evidence["needs"], "ci-ok")
        self.assertEqual(jobs["ci-ok"]["outputs"]["upstream-cancelled"],
                         "${{ steps.aggregate.outputs.upstream-cancelled }}")
        guard = evidence["steps"][0]
        for condition in ("always()", "cancelled()", "needs.ci-ok.result == 'cancelled'",
                          "needs.ci-ok.outputs.upstream-cancelled == 'true'"):
            self.assertIn(condition, guard["if"])
        for result, cancelled in (("cancelled", "true"), ("failure", "false")):
            with self.subTest(result=result):
                code, outputs, _ = self.aggregate("ci-ok", {"coverage-shard": result})
                self.assertEqual(code, 1)
                self.assertEqual(outputs["upstream-cancelled"], cancelled)
        guard_result = subprocess.run(["bash", "-c", guard["run"]], capture_output=True, text=True, timeout=5)
        self.assertEqual(guard_result.returncode, 1)
        self.assertIn("upstream cancelled", guard_result.stdout)

    def test_evidence_checks_publisher_inputs_before_running_it(self):
        steps = self.workflows["check.yml"]["jobs"]["ci-evidence"]["steps"]
        self.assertIn("/.github/scripts/pr_evidence.py", steps[1]["with"]["sparse-checkout"].splitlines())
        publish = steps[-1]
        self.assertEqual(publish["env"]["EVIDENCE_HEAD"], "${{ github.event.pull_request.head.sha }}")
        self.assertEqual(publish["env"]["GH_TOKEN"], "${{ github.token }}")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            summary = root / "summary"
            summary.touch()
            publisher = root / ".github/scripts/pr_evidence.py"
            publisher.parent.mkdir(parents=True)
            publisher.write_text("import sys\nassert sys.argv[1:] == ['publish']\nprint('published')\n")
            gh = root / "gh"
            gh.touch(mode=0o755)
            env = {"PATH": f"{root}{os.pathsep}{os.defpath}", "GH_TOKEN": "fixture", "EVIDENCE_HEAD": "a" * 40,
                   "GITHUB_RUN_ID": "12", "GITHUB_RUN_ATTEMPT": "2", "GITHUB_STEP_SUMMARY": str(summary)}
            for missing in (None, "GH_TOKEN", "EVIDENCE_HEAD", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "GITHUB_STEP_SUMMARY"):
                with self.subTest(missing=missing):
                    run = subprocess.run(
                        ["bash", "-c", publish["run"]], cwd=root,
                        env={k: v for k, v in env.items() if k != missing}, capture_output=True, text=True, timeout=5,
                    )
                    self.assertEqual(run.returncode, int(missing is not None), run.stderr)
                    self.assertIn("published" if missing is None else "ci-evidence requires", run.stdout)

    def test_container_inputs_is_an_always_run_gate_even_on_docs_only_changes(self):
        selector = self.workflows["check.yml"]["jobs"]["container-inputs"]
        self.assertEqual(selector["needs"], "job-inputs")
        self.assertEqual(selector["if"], "${{ !cancelled() && "
                         "(github.event_name != 'pull_request' || needs.job-inputs.result == 'success') }}")
        for selected in ("true", "false"):
            for result in ("failure", "cancelled", "skipped", "", "pending", "queued", "in_progress"):
                with self.subTest(selected=selected, result=result):
                    self.assertEqual(
                        self.run_aggregator("ci-ok", {"container-inputs": result}, selected=selected), 1
                    )

    def test_audio_receive_checks_the_packaged_entrypoint_when_the_dockerfile_exists(self):
        job = self.workflows["check.yml"]["jobs"]["audio-receive"]
        self.assertEqual(job["if"], "needs.job-inputs.outputs.reuse != 'true'")
        source, image = job["steps"][-2:]
        dockerfile = "hashFiles('crates/music-worker/Dockerfile')"
        entrypoint = "hashFiles('crates/music-worker/src/main.rs')"
        self.assertEqual(source["if"], f"{dockerfile} == '' || {entrypoint} == ''")
        self.assertEqual(image["if"], f"{dockerfile} != '' && {entrypoint} != ''")
        self.assertIn("--build-music-worker", source["run"])
        for command in ("--file crates/music-worker/Dockerfile", "^LD_(PRELOAD|AUDIT|LIBRARY_PATH)=",
                        'docker cp -L "$container:/music-worker" "$RUNNER_TEMP/music-worker.bin"',
                        '--music-worker-binary "$RUNNER_TEMP/music-worker.bin"'):
            self.assertIn(command, image["run"])

    def test_aggregators_accept_a_skip_only_when_the_selector_deselected_the_job(self):
        # Docs-only PRs: selector-gated jobs skip, always-run selectors and
        # lint still pass. Docs changes continue to select the worker lane.
        gated = {"rust-tests", "coverage-plan", "coverage-shard", "patch-coverage",
                 "coverage-build", "coverage-archive-shard",
                 "ignored-db-stores", "ignored-db-runtime",
                 "community-db", "moderation-db",
                 "parity-docs", "supply-chain", "fuzz-compile", "nextest", "db-compatibility"}
        for name in AGGREGATORS:
            with self.subTest(aggregator=name):
                skipped = {job: "skipped" for job in gated}
                self.assertEqual(self.run_aggregator(name, skipped, selected="false"), 0)
                for always_run in ("check", "audio-receive", "worker", "container-inputs"):
                    self.assertEqual(
                        self.run_aggregator(name, {**skipped, always_run: "skipped"}, selected="false"), 1,
                        f"{always_run} is an always-run gate and may never skip",
                    )

    def test_aggregate_requires_boolean_selection_and_real_results(self):
        for selection in ("", "FALSE", "unexpected"):
            with self.subTest(selection=selection):
                self.assertEqual(self.run_aggregator("ci-ok", {}, selected=selection), 1)
        for job in ("job-inputs", "db-compatibility", "worker", "patch-coverage"):
            for result in ("", "cancelled", "failure"):
                with self.subTest(job=job, result=result):
                    self.assertEqual(self.run_aggregator("ci-ok", {job: result}, selected="false"), 1)

    def test_fuzz_skip_is_independent_of_rust_and_requires_an_explicit_false(self):
        for rust, fuzz, result, want in (
            ("true", "false", "skipped", 0),
            ("false", "true", "skipped", 1),
            ("true", "", "skipped", 1),
            ("true", "invalid", "skipped", 1),
            ("true", "false", "failure", 1),
        ):
            with self.subTest(rust=rust, fuzz=fuzz, result=result):
                self.assertEqual(self.run_aggregator(
                    "ci-ok", {"fuzz-compile": result},
                    mode={"RUST_SELECTED": rust, "FUZZ_SELECTED": fuzz}), want)

    def test_docs_fixture_route_preserves_unrelated_regressions(self):
        jobs = self.workflows["check.yml"]["jobs"]
        full, docs = [step for step in jobs["check"]["steps"]
                      if step.get("name", "").startswith("Source-level CI gate regressions")]
        self.assertEqual(full["if"], "needs.job-inputs.outputs.workflow-fixtures != 'false'")
        self.assertEqual(docs["if"], "needs.job-inputs.outputs.workflow-fixtures == 'false'")
        with tempfile.TemporaryDirectory() as directory:
            suites = Path(directory) / "scripts/ci"
            suites.mkdir(parents=True)
            fixture = "import unittest\nclass Fixture(unittest.TestCase):\n def test_fixture(self): {}\n"
            (suites / "test_workflows.py").write_text(fixture.format("self.fail('workflow suite ran')"))
            (suites / "test_other.py").write_text(
                "from pathlib import Path\n" + fixture.format("Path('other-ran').touch()"))
            runner = "scripts/ci/run_unittests_parallel.py"
            self.assertIn(runner, docs["run"])
            command = docs["run"].replace(runner, str(ROOT / runner))
            run = subprocess.run(["bash", "-e", "-c", command], cwd=directory,
                                 env={**os.environ, "RUNNER_TEMP": directory},
                                 capture_output=True, text=True, timeout=30)
            self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
            self.assertTrue((Path(directory) / "other-ran").is_file())
            # The full route runs the workflow suite and fails on its failure.
            command = full["run"].replace(runner, str(ROOT / runner))
            run = subprocess.run(["bash", "-e", "-c", command], cwd=directory,
                                 env={**os.environ, "RUNNER_TEMP": directory},
                                 capture_output=True, text=True, timeout=30)
            self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
            self.assertIn("workflow suite ran", run.stdout)

    def test_gitleaks_runs_whatever_pr_lint_concluded(self):
        self.assertIn("!cancelled()", self.workflows["supply-chain.yml"]["jobs"]["gitleaks"]["if"])


if __name__ == "__main__":
    unittest.main()
