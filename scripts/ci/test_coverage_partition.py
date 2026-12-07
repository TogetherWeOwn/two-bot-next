"""Offline contracts for the coverage partition runner, planner layout and legs step."""

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest
import unittest.mock

import yaml

ROOT = Path(__file__).resolve().parents[2]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


runner = load("coverage_partition", "scripts/ci/coverage_partition.py")
planner = load("plan_coverage_shards", "scripts/ci/plan-coverage-shards.py")
merge = load("merge_coverage_shards", "scripts/ci/merge-coverage-shards.py")
tree_reuse = load("tree_reuse", "scripts/ci/tree_reuse.py")

# A libtest stand-in: --list (FAKE_SILENT_LIST drops the summary), --exact, --ignored, substring
# --skip, --logfile and positional filters; executed tests go to $FAKE_LOG.
FAKE_LIBTEST = textwrap.dedent('''\
    #!/usr/bin/env python3
    import os, sys
    TESTS = {"a::one": False, "a::two": False, "a::two_more": False,
             "b::three": False, "b::four": False, "db::slow": True, "db::slower": True}
    args = sys.argv[1:]
    skips = [args[i + 1] for i, arg in enumerate(args) if arg == "--skip"]
    filters = [a for i, a in enumerate(args) if not a.startswith("--") and args[i - 1] not in ("--skip", "--logfile")]
    flags = {a.split("=")[0] for a in args if a.startswith("--")}
    hit = (lambda n, f: n == f) if "--exact" in flags else (lambda n, f: f in n)
    names = [n for n in sorted(TESTS) if (not filters or any(hit(n, f) for f in filters))
             and not any(hit(n, s) for s in skips) and ("--ignored" not in flags or TESTS[n])]
    if "--list" in flags:
        sys.exit(print("".join(f"{n}: test\\n" for n in names) + ("" if os.environ.get("FAKE_SILENT_LIST")
                       else f"\\n{len(names)} tests, 0 benchmarks\\n"), end=""))
    ran = [n for n in names if "--ignored" in flags or not TESTS[n]][:int(os.environ.get("FAKE_STOP", "99"))]
    with open(os.environ["FAKE_LOG"], "a") as log:
        log.writelines(n + "\\n" for n in ran)
        log.write("x" * int(os.environ.get("FAKE_WRITE", "0")))
    if "--logfile" in flags:
        with open(args[args.index("--logfile") + 1], "w") as results:
            skipped = "ignored: needs a db,\\nset by CI"  # a two-line ignore reason
            results.writelines(f"{'ok' if n in ran else skipped} {n}\\n" for n in names if n in ran or TESTS[n])
    sys.exit(int(os.environ.get("FAKE_EXIT", "0")))
''')


class RunnerUnitTests(unittest.TestCase):
    def test_parse_partition_accepts_only_k_of_n(self):
        self.assertEqual(runner.parse_partition("0/1"), (0, 1))
        self.assertEqual(runner.parse_partition("5/6"), (5, 6))
        for bad in ("6/6", "1/0", "-1/2", "01/2", "1/02", "1", "a/b", " 1/2", "1/2 "):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                runner.parse_partition(bad)

    def test_result_log_counts_only_passed_records_and_rejects_failures(self):
        log = "ok b\nignored a\nignored: needs a db\nand a second line c\nok d\n"
        self.assertEqual(runner.completed(log), ["b", "d"])
        # libtest's --report-time suffix is not part of the name; other text is.
        self.assertEqual(runner.completed("ok b <0.000s>\nok a::c <12.345s>\n"), ["a::c", "b"])
        self.assertEqual(runner.completed("ok b <fast>\nok c <1.2s>\nok d <0.000s> extra\n"), [])
        for bad in ("failed a\n", "ok b\nfailed: boom a\n", "ok b <0.000s>\nfailed c <0.000s>\n"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                runner.completed(bad)

    def test_parse_list_requires_a_matching_summary(self):
        self.assertEqual(runner.parse_list("b: test\na: test\nc: benchmark\n\n2 tests, 1 benchmark\n"), ["a", "b", "c"])
        self.assertEqual(runner.parse_list("0 tests, 0 benchmarks\n"), [])
        for bad in ("a: test\nrunning 1 test\n\n1 test, 0 benchmarks\n", "a: test\na: test\n\n2 tests, 0 benchmarks\n",
                    "a: test\n\n2 tests, 0 benchmarks\n", "a: test\n", ""):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                runner.parse_list(bad)

    def test_partitions_are_disjoint_and_complete(self):
        names = [f"m{i % 7}::t{i}" for i in range(53)]
        for count in (1, 2, 5, 6, 60):
            with self.subTest(count=count):
                parts = [runner.select(names, k, count) for k in range(count)]
                flat = [name for part in parts for name in part]
                self.assertEqual(sorted(flat), sorted(names))
                self.assertEqual(len(flat), len(set(flat)))
                self.assertLessEqual(max(map(len, parts)) - min(map(len, parts)), 1)
        self.assertEqual(runner.select(reversed(names), 1, 6), runner.select(names, 1, 6))


class RunnerExecutionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.binary = Path(self.temp.name, "fake-libtest")
        self.binary.write_text(FAKE_LIBTEST)
        self.binary.chmod(0o755)
        self.log = Path(self.temp.name, "ran.log")

    def run_runner(self, partition, *args, inner="", fake_exit="0", inventory="inventory.tsv"):
        self.inventory = Path(self.temp.name, inventory)
        env = dict(os.environ, FAKE_LOG=str(self.log), FAKE_EXIT=fake_exit,
                   TWO_COV_PARTITION=partition, TWO_COV_INNER_RUNNER=inner,
                   TWO_COV_INVENTORY=str(self.inventory) if inventory else "")
        return subprocess.run([sys.executable, str(ROOT / "scripts/ci/coverage_partition.py"),
                               str(self.binary), *args], env=env, capture_output=True,
                              text=True, timeout=60)

    def ran(self):
        text = self.log.read_text() if self.log.exists() else ""
        self.log.unlink(missing_ok=True)
        return text.split()

    def test_union_of_partitions_equals_the_unpartitioned_run(self):
        for args in ([], ["--skip", "two"], ["--ignored", "--test-threads=1"],
                     ["--ignored", "--skip", "slower"]):
            with self.subTest(args=args):
                whole = self.run_runner("", *args)
                self.assertEqual(whole.returncode, 0, whole.stderr)
                expected = self.ran()
                self.assertTrue(expected)
                union, records = [], set()
                for k in range(3):
                    part = self.run_runner(f"{k}/3", *args)
                    self.assertEqual(part.returncode, 0, part.stderr)
                    self.assertIn(f"coverage partition {k}/3: fake-libtest:", part.stderr)
                    union.extend(self.ran())
                    records.add(self.inventory.read_text())
                    self.inventory.unlink()
                self.assertEqual(sorted(union), sorted(expected))
                # Every partition records the same inventory line for the binary.
                [record] = records
                self.assertRegex(record, r"^fake-libtest\t\d+\t[0-9a-f]{64}\n$")
                # The record names the whole listing under the same arguments.
                listed = subprocess.run([str(self.binary), *args, "--list"], capture_output=True,
                                        text=True, check=True).stdout.splitlines()
                names = sorted(line[:-len(": test")] for line in listed if line.endswith(": test"))
                self.assertEqual(
                    record, f"fake-libtest\t{len(names)}\t"
                            f"{hashlib.sha256(chr(10).join(names).encode()).hexdigest()}\n")

    def test_substring_skip_still_applies_before_exact_selection(self):
        # "two" skips a::two and a::two_more; exact filters must not revive them.
        for k in range(2):
            self.assertEqual(self.run_runner(f"{k}/2", "--skip", "two").returncode, 0)
            self.assertFalse({"a::two", "a::two_more"} & set(self.ran()))

    def test_listing_without_a_summary_fails_closed(self):
        # A binary that lists nothing (no libtest summary) must not be skipped.
        with unittest.mock.patch.dict(os.environ, {"FAKE_SILENT_LIST": "1"}):
            result = self.run_runner("0/2")
        self.assertEqual((result.returncode, self.ran()), (1, []), result.stderr)

    def test_tests_may_write_files_larger_than_the_output_cap(self):
        # Backup tests write large dumps; only listings and result logs are capped.
        env = {"FAKE_LOG": str(self.log), "FAKE_WRITE": "4096", "TWO_COV_PARTITION": "0/2",
               "TWO_COV_INVENTORY": str(Path(self.temp.name, "inventory.tsv"))}
        with unittest.mock.patch.dict(os.environ, env), unittest.mock.patch.object(runner, "OUTPUT_CAP_BYTES", 1024):
            self.assertEqual(runner.main([str(self.binary)]), 0)
        self.assertGreater(self.log.stat().st_size, 4096)

    def test_early_successful_exit_fails_closed(self):
        # The binary exits 0 after running only one of its selected tests.
        with unittest.mock.patch.dict(os.environ, {"FAKE_STOP": "1"}):
            result = self.run_runner("0/2")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("did not complete every selected test", result.stderr)

    def test_empty_partition_succeeds_and_exit_status_reaches_cargo(self):
        result = self.run_runner("5/6", "--ignored")
        self.assertEqual((result.returncode, self.ran()), (0, []), result.stderr)
        self.assertIn("0 of 2 listed tests", result.stderr)
        self.assertEqual(self.run_runner("0/2", fake_exit="101").returncode, 101)
        self.assertEqual(self.run_runner("", fake_exit="101").returncode, 101)

    def test_only_ignored_sweep_defers_member_moderation_binary(self):
        build = self.binary.parent / "build"
        fixture_path = Path("b16cc71a11f8fffd/out/member_moderation_db-b16cc71a11f8fffd")
        moderation = build / "two-bot-core" / fixture_path
        moderation.parent.mkdir(parents=True)
        self.binary.rename(moderation)
        self.binary = moderation
        with unittest.mock.patch.dict(os.environ, {"TWO_COV_SKIP_MEMBER_MODERATION_DB": "1"}):
            for partition in ("", "0/2", "1/2"):
                result = self.run_runner(partition, "--ignored")
                self.assertEqual((result.returncode, self.ran()), (0, []), result.stderr)
                self.assertIn("reserved for a dedicated coverage leg", result.stdout)
            self.assertEqual(self.run_runner("0/1").returncode, 0)
            self.assertIn("a::one", self.ran())
            other_crate = build / "two-bot-store" / fixture_path
            other_crate.parent.mkdir(parents=True)
            audit = moderation.with_name("member_audit_suppression_db-b16cc71a11f8fffd")
            for other in (other_crate, audit):
                os.link(moderation, other)
                self.binary = other
                self.assertEqual(self.run_runner("0/1", "--ignored").returncode, 0)
                self.assertEqual(self.ran(), ["db::slow", "db::slower"])
        self.binary = moderation
        self.assertEqual(self.run_runner("", "--ignored").returncode, 0)
        self.assertEqual(self.ran(), ["db::slow", "db::slower"])

    def test_malformed_partition_or_missing_inventory_fails_closed_without_running(self):
        for partition, inventory in (("2/2", "inventory.tsv"), ("0/2", "")):
            result = self.run_runner(partition, inventory=inventory)
            self.assertEqual(result.returncode, 1)
            self.assertIn(f"::error::coverage partition {partition}", result.stderr)
            self.assertEqual(self.ran(), [])

    def test_inner_runner_wraps_listing_and_run(self):
        wrapper = Path(self.temp.name, "wrap")
        trace = Path(self.temp.name, "wrap.log")
        wrapper.write_text(f'#!/bin/sh\necho wrapped >> "{trace}"\nexec "$@"\n')
        wrapper.chmod(0o755)
        result = self.run_runner("0/2", inner=f"{wrapper}")
        self.assertEqual(result.returncode, 0, result.stderr)
        # Listing, the exact re-listing, the ignored listing and the run all
        # go through the wrapper.
        self.assertEqual(trace.read_text().split(), ["wrapped"] * 4)
        self.assertTrue(self.ran())

    def test_selection_mismatch_fails_closed(self):
        lists = iter([["a", "b"], ["a"]])
        with unittest.mock.patch.object(runner, "listing", lambda command: next(lists)), \
                self.assertRaisesRegex(ValueError, "different set"):
            runner.plan(["bin"], 1, 2)


class PlannerExecutionTests(unittest.TestCase):
    def test_workflow_groups_the_full_inventory_by_event(self):
        workflow = yaml.safe_load((ROOT / ".github/workflows/check.yml").read_text())
        [step] = [step for step in workflow["jobs"]["coverage-plan"]["steps"]
                  if step.get("id") == "plan"]
        full_legs = [leg["id"] for leg in planner.FULL_LEGS]
        dedicated = [leg for leg in full_legs if leg not in planner.SWEEP_LEGS]
        for event in ("pull_request", "push", "merge_group", "workflow_dispatch", "schedule"):
            is_pr = event == "pull_request"
            partitions = 2 if is_pr else 8
            with tempfile.TemporaryDirectory() as temp, self.subTest(event=event):
                root = Path(temp)
                (root / "scripts").symlink_to(ROOT / "scripts", target_is_directory=True)
                output = root / "outputs"
                env = dict(os.environ, PLAN_EVENT=event, PLAN_FULL=str(is_pr).lower(),
                           PLAN_BASE="HEAD", PLAN_HEAD="HEAD", PLAN_REF="refs/heads/main",
                           SWEEP_PARTITIONS=step["env"]["SWEEP_PARTITIONS"], GITHUB_OUTPUT=str(output))
                proc = subprocess.run(["bash", "-c", step["run"]], cwd=root, env=env,
                                      capture_output=True, text=True, timeout=30)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                outputs = dict(line.split("=", 1) for line in output.read_text().splitlines())
                shards = json.loads(outputs["matrix"])["include"]
                expected = [
                    f"sweep-nonignored:{index}/{partitions} sweep-ignored:{partitions - 1 - index}/{partitions}"
                    for index in range(partitions)
                ] + ["sweep-extras"]
                groups = [dedicated] if is_pr else [dedicated[::2], dedicated[1::2]]
                expected.extend(" ".join(group) for group in groups)
                self.assertEqual(shards, [{"shard_index": i, "legs": legs}
                                          for i, legs in enumerate(expected)])
                self.assertEqual(json.loads(outputs["archive-matrix"])["include"], [] if is_pr else shards[1:3])
                self.assertEqual(outputs["widened"], "true")
                self.assertEqual(outputs["legs"].split(), full_legs)
                self.assertEqual(int(outputs["expected-shards"]), 4 if is_pr else 11)
                if is_pr:
                    self.assertEqual(len(shards), tree_reuse.PR_SHARDS)
                merge.check_leg_tokens(entry["legs"] for entry in shards)

    def test_full_plan_splits_both_sweeps_into_paired_partitions(self):
        result = planner._full_plan(2, "test")
        shards = planner.execution_shards(result, 6)
        self.assertEqual(shards[0], ["sweep-nonignored:0/6", "sweep-ignored:5/6"])
        self.assertEqual(shards[5], ["sweep-nonignored:5/6", "sweep-ignored:0/6"])
        self.assertEqual(shards[6], ["sweep-extras"])
        dedicated = [leg for shard in shards[7:] for leg in shard]
        self.assertEqual(len(shards), 9)
        self.assertEqual(sorted(dedicated),
                         sorted(leg for leg in result["legs"] if not leg.startswith("sweep-")))
        merge.check_leg_tokens(" ".join(shard) for shard in shards)

    def test_every_partition_count_covers_each_sweep_exactly_once(self):
        result = planner._full_plan(4, "test")
        for count in (1, 2, 3, 6, 9):
            with self.subTest(count=count):
                shards = planner.execution_shards(result, count)
                tokens = [token for shard in shards for token in shard]
                for sweep in planner.SWEEP_LEGS:
                    parts = sorted(t for t in tokens if t.startswith(sweep + ":"))
                    self.assertEqual(parts, sorted(f"{sweep}:{k}/{count}" for k in range(count)))
                    self.assertNotIn(sweep, tokens)
                merge.check_leg_tokens(" ".join(shard) for shard in shards)

    def test_scoped_plan_keeps_only_selected_dedicated_legs(self):
        result = {"legs": ["sweep-nonignored", "sweep-ignored", "core-feeds_store"],
                  "shards": [["sweep-nonignored", "core-feeds_store"], ["sweep-ignored"]]}
        shards = planner.execution_shards(result, 2)
        self.assertEqual(shards, [["sweep-nonignored:0/2", "sweep-ignored:1/2"],
                                  ["sweep-nonignored:1/2", "sweep-ignored:0/2"],
                                  ["sweep-extras"],
                                  ["core-feeds_store"]])

    def test_cli_writes_the_execution_layout(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp, "plan.json")
            self.assertEqual(planner.main(["--full", "--shards", "2", "--sweep-partitions", "3",
                                           "--output", str(out)]), 0)
            plan = merge.decode_json(out.read_text(), max_depth=4)
        self.assertEqual(plan["execution"][:3], [
            ["sweep-nonignored:0/3", "sweep-ignored:2/3"],
            ["sweep-nonignored:1/3", "sweep-ignored:1/3"],
            ["sweep-nonignored:2/3", "sweep-ignored:0/3"],
        ])


class LegsStepTests(unittest.TestCase):
    """Run the real legs step with stubbed tools and record each cov call."""

    @classmethod
    def setUpClass(cls):
        workflow = yaml.safe_load((ROOT / ".github/workflows/check.yml").read_text())
        [step] = [step for step in workflow["jobs"]["coverage-shard"]["steps"]
                  if step.get("id") == "legs"]
        cls.script = step["run"]
        cls.bootstrap_url = step["env"]["TWO_TEST_DATABASE_URL"]

    def run_step(self, legs, planned="", **extra_env):
        with tempfile.TemporaryDirectory() as temp:
            calls = Path(temp, "calls")
            stubs = {
                "rustup": "", "curl": "", "sha256sum": "cat >/dev/null",
                "tar": 'cp "$COV_STUB" "$RUNNER_TEMP/cargo-llvm-cov"',
                "uname": "echo x86_64",
                "cov": ('[[ "$*" == *--output-path* ]] && { echo SF:x > "${@: -1}"; exit 0; }\n'
                        '[[ "$*" == report* ]] && exit 0\n'
                        '[[ "$*" == *" --exact "* && -z "${NO_RECEIPT:-}" ]] && echo "test '
                        'self_role_runtime::tests::admission_fresh_reads_recovery_and_both_lease_renewals ... ok"\n'
                        'echo "${TWO_COV_PARTITION-unset}|'
                        '${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER-unset}|$*" >> "$CALLS"\n'
                        'printf "database=%s\\n" "$TWO_TEST_DATABASE_URL"\n'
                        'if [ "${TRACE_TEST_DATABASE:-}" = 1 ]; then '
                        'printf "test_database=%s\\n" "$TEST_DATABASE_URL"; fi\n'
                        'if [ "${REPORT_PG_ENV:-}" = 1 ]; then '
                        'printf "libpq=%s/%s/%s\\n" "${PGPASSWORD-unset}" "${PGPASSFILE-unset}" '
                        '"${PGOPTIONS-unset}"; fi\n'
                        'if [ "${TWO_COV_SKIP_MEMBER_MODERATION_DB:-}" = 1 ]; then echo skip-moderation; fi\n'
                        '[[ " $* " != *" --test ${FAIL_TARGET:-} "* ]]'),
            }
            for name, body in stubs.items():
                Path(temp, name).write_text(f"#!/bin/bash\n{body}\n")
                Path(temp, name).chmod(0o755)
            env = dict(os.environ, PATH=f"{temp}:{os.environ['PATH']}", COV_STUB=f"{temp}/cov",
                       RUNNER_TEMP=temp, GITHUB_WORKSPACE=temp, SHARD_LEGS=legs, SHARD_INDEX="0",
                       CALLS=str(calls), PAPERCLIP_RUN_SCRATCH_DIR=f"{temp}/scratch", PLANNED_LEGS=planned,
                       TWO_TEST_DATABASE_URL=self.bootstrap_url,
                       **extra_env)
            env.pop("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER", None)
            run = subprocess.run(["bash", "-c", self.script], env=env, capture_output=True,
                                 text=True, timeout=60)
            lines = calls.read_text().splitlines() if calls.exists() else []
        return run, [line.split("|", 2) for line in lines]

    def sweeps(self, calls):
        return {("ignored" if "-- --ignored" in args else "nonignored"): (part, runner)
                for part, runner, args in calls
                if args.startswith("llvm-cov --workspace --lib --bins --tests")
                and "-- property_" not in args}

    def test_cutover_db_legs_preserve_runtime_settings_and_fail_closed(self):
        # Pin the former runtime steps' default features, locked test targets
        # and libtest modes. The game report is the only non-ignored inventory.
        cases = {
            "legacy_verify_db": ("", "--ignored "),
            "legacy_tls_fence": ("", "--ignored "),
            "staging_migrate_db": ("", "--ignored "),
            "raid_list_db": (":", "--ignored "),
            "reengagement_list_db": (":", "--ignored "),
            "game_activity_report_db": (":", ""),
        }
        for target, (password, mode) in cases.items():
            command = (
                f"llvm-cov --no-report -p two-bot-cutover --test {target} --locked -- "
                f"{mode}--test-threads=1 --skip regenerate_reference_docs"
            )
            for failure in ("", target):
                with self.subTest(target=target, failure=bool(failure)):
                    run, calls = self.run_step(f"cutover-{target}", FAIL_TARGET=failure)
                    self.assertEqual([(part, args) for part, _, args in calls], [("", command)])
                    self.assertEqual(run.stdout.splitlines(), [
                        f"database=postgres://agent_test{password}@agent-testdb:5432/agent_test",
                    ])
                    self.assertEqual(run.returncode, int(bool(failure)), run.stderr)

    def test_member_moderation_leg_runs_once_and_fails_shard_on_error(self):
        legs = "sweep-ignored:1/2 core-member_moderation_db"
        command = (
            "llvm-cov --no-report -p two-bot-core --features db --locked "
            "--test member_moderation_db -- --ignored --test-threads=1 --skip regenerate_reference_docs"
        )
        for failure in ("", "member_moderation_db"):
            with self.subTest(failure=failure):
                run, calls = self.run_step(legs, FAIL_TARGET=failure)
                self.assertEqual([(part, args) for part, _, args in calls if part == ""], [("", command)])
                self.assertEqual(run.stdout.splitlines(), [
                    f"database={self.bootstrap_url}",
                    "skip-moderation",
                    "database=postgres://agent_test:@agent-testdb:5432/agent_test",
                ])
                self.assertEqual(run.returncode, int(bool(failure)), run.stderr)
                if failure:
                    self.assertIn("tests failed in a gating coverage run", run.stderr)
                    self.assertIn("gating coverage tests failed", run.stderr)

    def test_feeds_store_leg_uses_postgres_and_propagates_test_failure(self):
        for failure in ("", "feeds_store"):
            with self.subTest(failure=bool(failure)):
                run, calls = self.run_step("core-feeds_store", FAIL_TARGET=failure)
                self.assertEqual([(part, args) for part, _, args in calls], [(
                    "", "llvm-cov --no-report -p two-bot-core --features db --test feeds_store "
                    "--locked -- --ignored --test-threads=1 --skip regenerate_reference_docs",
                )])
                self.assertEqual(run.stdout.splitlines(), [
                    "database=postgres://agent_test@agent-testdb:5432/agent_test",
                ])
                self.assertEqual(run.returncode, int(bool(failure)), run.stderr)

    def test_discord_channel_legs_preserve_runtime_settings_and_fail_closed(self):
        for target in (
            "channel_moderation_runtime",
            "internal_channel_moderation",
            "mutation_429_proves_no_effect_channel",
        ):
            command = (
                f"llvm-cov --no-report -p two-bot-discord --features db --locked --test {target} "
                "-- --include-ignored --test-threads=1 --skip regenerate_reference_docs"
            )
            # Only the shared-router step cleared inherited libpq settings.
            pg_env = {}
            expected = ["database=postgres://agent_test@agent-testdb:5432/agent_test"]
            if target == "channel_moderation_runtime":
                pg_env = dict(REPORT_PG_ENV="1", PGPASSWORD="fixture",
                              PGPASSFILE="fixture", PGOPTIONS="fixture")
                expected.append("libpq=unset/unset/unset")
            for failure in ("", target):
                with self.subTest(target=target, fail=bool(failure)):
                    run, calls = self.run_step(
                        f"discord-{target}", FAIL_TARGET=failure, **pg_env,
                    )
                    self.assertEqual([(part, args) for part, _, args in calls], [("", command)])
                    self.assertEqual(run.stdout.splitlines(), expected)
                    self.assertEqual(run.returncode, int(bool(failure)), run.stderr)
                    if failure:
                        self.assertIn("patch coverage measurement failed", run.stderr)

    def test_partitioned_shard_runs_only_its_sweep_partitions(self):
        run, calls = self.run_step("sweep-nonignored:1/6 sweep-ignored:4/6")
        self.assertEqual(run.returncode, 0, run.stderr)
        sweeps = self.sweeps(calls)
        self.assertEqual({k: v[0] for k, v in sweeps.items()},
                         {"nonignored": "1/6", "ignored": "4/6"})
        for _, runner_cmd in sweeps.values():
            self.assertTrue(runner_cmd.endswith("/scripts/ci/coverage_partition.py"), runner_cmd)
        # Serial re-runs belong to the sweep-extras shard and the starboard
        # replay to the ignored base partition.
        joined = "\n".join(args for _, _, args in calls)
        self.assertNotIn("-- property_", joined)
        self.assertNotIn("ops_overrides_acceptance_tests:: --test-threads=1", joined)
        self.assertNotIn("starboard_store", joined)

    def test_starboard_replay_runs_the_whole_inventory_only_on_ignored_base(self):
        replay = (
            "llvm-cov --no-report -p two-bot-store --locked "
            "--test starboard_store --test starboard_api --test starboard_config_updated_at "
            "-- --ignored --test-threads=1 --skip regenerate_reference_docs"
        )
        cases = {
            "sweep-nonignored:1/6 sweep-ignored:0/6": True,
            "sweep-ignored": True,
            "sweep-nonignored:0/6 sweep-ignored:1/6": False,
            "sweep-nonignored:0/6": False,
        }
        for legs, expected in cases.items():
            with self.subTest(legs=legs):
                run, calls = self.run_step(
                    legs, TRACE_TEST_DATABASE="1", TEST_DATABASE_URL=self.bootstrap_url,
                )
                self.assertEqual(run.returncode, 0, run.stderr)
                dedicated = [
                    (part, args) for part, _, args in calls
                    if args.startswith("llvm-cov --no-report")
                ]
                self.assertEqual(dedicated, [("", replay)] if expected else [])
                urls = [self.bootstrap_url] * len(self.sweeps(calls))
                if expected:
                    urls.append("postgres://agent_test@agent-testdb:5432/agent_test")
                self.assertEqual(
                    [line.removeprefix("test_database=") for line in run.stdout.splitlines()
                     if line.startswith("test_database=")],
                    urls,
                )

    def test_starboard_replay_propagates_each_target_failure(self):
        for target in ("starboard_store", "starboard_api", "starboard_config_updated_at"):
            with self.subTest(target=target):
                run, calls = self.run_step("sweep-ignored:0/6", FAIL_TARGET=target)
                self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
                self.assertIn(f"--test {target} ", calls[-1][2])
                self.assertIn("patch coverage measurement failed to build or report", run.stderr)

    def test_extras_shard_runs_the_serial_reruns_unpartitioned(self):
        run, calls = self.run_step("sweep-extras")
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(self.sweeps(calls), {})
        extras = [(part, args) for part, _, args in calls
                  if "-- property_" in args or "--exact --ignored" in args
                  or "ops_overrides_acceptance_tests:: --test-threads=1" in args]
        self.assertEqual(len(extras), 3, calls)
        self.assertTrue(all(part == "" for part, _ in extras), extras)
        # The first run builds every sweep target before the property budget.
        self.assertIn("--exact --ignored", calls[0][2])
        self.assertNotIn("starboard_store", "\n".join(args for _, _, args in calls))
        # Invite saturation falls back here only when no shard plans its leg.
        invite = "--test invite_uses_saturation_acceptance"
        self.assertEqual(sum(invite in args for _, _, args in calls), 1)
        _, planned = self.run_step("sweep-extras", "store-invite_uses_saturation_acceptance")
        self.assertFalse(any(invite in args for _, _, args in planned))

    def test_extras_shard_fails_when_the_exact_fixture_does_not_run(self):
        # An --exact filter that matches no test exits 0; the receipt check
        # still fails the step after every other run and the report.
        run, calls = self.run_step("sweep-extras", NO_RECEIPT="1")
        self.assertEqual(run.returncode, 1)
        self.assertIn("self-role fixture did not run and pass exactly once", run.stderr)
        self.assertTrue(any("-- property_" in args for _, _, args in calls))

    def test_merge_rejects_a_partitioned_extras_shard(self):
        with self.assertRaisesRegex(ValueError, "cannot be partitioned"):
            merge.check_leg_tokens(["sweep-extras:0/1"])

    def test_unpartitioned_sweeps_run_whole(self):
        run, calls = self.run_step("sweep-nonignored sweep-ignored")
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual({k: v[0] for k, v in self.sweeps(calls).items()},
                         {"nonignored": "", "ignored": ""})

    def test_malformed_or_duplicate_tokens_fail_before_any_run(self):
        for legs in ("sweep-ignored:6/6", "sweep-ignored:1", "core-feeds_store:0/2",
                     "sweep-ignored:0/2 sweep-ignored:1/2", "sweep-ignored sweep-ignored:0/1",
                     "sweep-ignored:01/2", "sweep-ignored\tcore-feeds_store"):
            with self.subTest(legs=legs):
                run, calls = self.run_step(legs)
                self.assertEqual(run.returncode, 1, run.stderr)
                self.assertEqual(calls, [])


if __name__ == "__main__":
    unittest.main()
