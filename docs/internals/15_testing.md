# Testing

## What to test

"Assert what the code's users can observe, so that the test fails when that behavior breaks and keeps passing when only the internals change." ([pstack](https://github.com/backnotprop/pstack/blob/main/skills/principle-test-behavior-not-implementation/SKILL.md))

## Where tests live

- Rust unit and integration tests sit next to each crate, with cross-crate tests in `tests/` and fuzz targets in `fuzz/`.
- Database tests run only against the disposable Postgres service CI provisions (`agent-testdb`), never staging or production. A configured connection or setup failure fails the test, not skips it.
- The Worker in `wrangler/` has npm tests (`npm test --prefix wrangler`).
- Deploy, admission, rollback and release tooling in `scripts/` and `.github/scripts/` has Python and Node tests. `worker check` runs every `test_*.py`, `test-*.py` and `test-*.mjs` file under `scripts/`, `wrangler/scripts/` and `tests/` through [`run_script_tests.py`](../../scripts/ci/run_script_tests.py), so name a new test that way; a file that cannot run there carries a dated `ci-skip:` line.

## Running

Local Rust builds go through `python3 scripts/cargo_cache.py run -- test -p <package> <test> -- --exact`.
