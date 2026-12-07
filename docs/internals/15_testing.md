# Testing

## Where tests live

- Rust unit and integration tests sit next to each crate, with cross-crate tests in `tests/` and fuzz targets in `fuzz/`.
- Database tests run only against the disposable Postgres service CI provisions (`agent-testdb`), never staging or production. A configured connection or setup failure fails the test, not skips it.
- The Worker in `wrangler/` has npm tests (`npm test --prefix wrangler`).
- Deploy, admission, rollback and release tooling in `scripts/` and `.github/scripts/` has Python and Node tests that the `worker check` job runs.

## What to test

Keep a test when it pins behavior a member, an operator or the deploy gates depend on: command and permission behavior, settings and stores, the shared schema contract with two-web-next, secret redaction, deploy admission and rollback. Do not add a test that only restates the implementation.

## Running

GitHub Actions runs the full suites. Locally, reproduce one failing test or crate from the failing job; Rust builds go through `python3 scripts/cargo_cache.py run -- test -p <package> <test> -- --exact`.

## Evidence

Record the reviewed head SHA and exact-head Actions run and job links with conclusions as CI evidence, not local transcripts.
