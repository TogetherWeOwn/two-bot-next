# Testing

## What to test

"Assert what the code's users can observe, so that the test fails when that behavior breaks and keeps passing when only the internals change." ([pstack](https://github.com/backnotprop/pstack/blob/main/skills/principle-test-behavior-not-implementation/SKILL.md))

## Where tests live

- Rust unit and integration tests sit next to each crate, with cross-crate tests in `tests/` and fuzz targets in `fuzz/`.
- Database tests run only against the disposable Postgres service CI provisions (`agent-testdb`), never staging or production. A configured connection or setup failure fails the test, not skips it.
- `Test` runs every Rust test it compiles, except the backfill tests named in [`check_skipped_tests.py`](../../scripts/ci/check_skipped_tests.py). No maintainer has approved those, and `Test` fails after 2027-01-31 if any are left. The same script asks each compiled program for its tests and compares them with what ran. It fails on any other test that `#[ignore]`, `--skip`, a name filter or a missing run leaves out, and on a `crates/*/tests/*.rs` file that no program compiles.
- That check does not see a test behind a feature or platform CI does not build, any other file that no target includes, or a test that returns early by itself.
- The Worker in `wrangler/` has npm tests (`npm test --prefix wrangler`).
- Deploy, admission, rollback and release tooling in `scripts/` and `.github/scripts/` has Python and Node tests. `Lint` runs every `test_*.py`, `test-*.py` and `test-*.mjs` file under `scripts/`, `wrangler/scripts/` and `tests/` through [`run_script_tests.py`](../../scripts/ci/run_script_tests.py), so name a new test that way; a file that cannot run there carries a dated `ci-skip:` line.

## Running

Local Rust builds go through `python3 scripts/cargo_cache.py run -- test -p <package> <test> -- --exact`.

## Rules with a check

Each rule covers a mistake that happened here more than once. The check fails when it happens again. Delete a rule once its mistake can no longer happen.

| Rule | Enforced by |
| --- | --- |
| Do not leave a Rust test out of CI. A new test gets no exception. | `scripts/ci/check_skipped_tests.py`, in `Test` |
| Set `defaults.run.shell: bash` on a job that runs in a container. Where a step pipes into `tee`, set `shell: bash` or `set -o pipefail`. | `.github/scripts/workflow-policy.test.cjs`, in `Lint` |
| Change the metrics scrape limit in the Worker, `two_bot_core::metrics` and `scripts/script_intake.py` together. | `scripts/ci/test_script_intake.py`, in `Lint` |
| Give each supervised job that emits metrics its own label in `two_bot_core::metrics::JOBS`. | `wrangler/test/alert-job-catalog.test.ts`, in `worker check` |
