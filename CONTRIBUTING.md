# Contributing

Every change lands through a pull request into `main`. Name the branch
`type/short-slug`, keep each PR to one logical change, and use a Conventional
Commits title (`type(scope): summary`): the release notes are built from the
squash-merge titles. This repository is public, so put no internal ticket id,
private host or credential in a title, body, commit or branch name. Report a
vulnerability privately; see [`SECURITY.md`](SECURITY.md).


### CI lanes

`check.yml` runs its Rust work as parallel lanes that all start once `job-inputs`
finishes: `check` (lint: offline guards, cargo-deny, fmt, clippy), the sharded
`patch coverage` measurement (`coverage-plan` selects the legs, the
`coverage-shard` matrix runs them, `patch-coverage` merges and gates) and two
database lanes, `ignored db (stores)` and `ignored db (runtime)`. The
`sweep-nonignored` and `sweep-ignored` coverage legs are the gating runs of the unit, binary,
integration, ignored and doc tests; a test failure fails them after the LCOV upload, so
test and coverage verdicts stay separate. Each sweep shard builds or restores the instrumented
workspace once and runs one libtest partition of each sweep (`<leg>:<k>/<n>`, run
by `scripts/ci/coverage_partition.py`). Pull requests use two sweep shards and
group their selected dedicated legs in one shard. Full runs on main pushes,
merge groups, manual dispatches and schedules use eight sweep shards and two
dedicated shards. Both layouts run the once-per-run steps (serial re-runs,
doc tests, lifecycle check, metrics RSS) on one `sweep-extras` shard.

In a full run, two of the eight sweep shards consume a shared coverage archive
instead of compiling: the shard that runs `sweep-nonignored:1/8` with
`sweep-ignored:6/8` and the shard that runs `sweep-nonignored:2/8` with
`sweep-ignored:5/8` (the `coverage-archive-shard` jobs). The `coverage archive
build` job (`coverage-build`) compiles the instrumented workspace once, records
each Cargo test harness with its working directory and runtime environment, and
uploads the archive as `coverage-build-<run attempt>` (seven-day retention). Each
consumer checks the archive digest from the build job's output, the run, the
event SHA and tree, and the workspace path, extracts only validated members, then
replays the recorded harnesses through the same partition runner
(`scripts/ci/coverage_archive.py unpack` and `replay`). A refused archive, a
mismatched checkout or run, or a recorded harness inventory that disagrees with
Cargo's compiled test inventory fails the job, and `ci-ok` requires the build
job. The other six sweep shards, the dedicated shards, `sweep-extras` and every
pull request shard keep compiling their own instrumented build, and the
partition selection, coverage gates and artifact policy are unchanged.

For a baseline on the same revision, dispatch `check.yml` with
`coverage_archive_baseline` set. The run skips `coverage-build` and the archive
consumers and runs every planned shard through `coverage-shard` with the
original per-shard compilation, in its own `-baseline` concurrency group. Compare
its coverage report and runner minutes with a default dispatch of that revision.
Dispatch is validation, not a waiver of merge requirements. The uninstrumented
`rust tests` and `rust nextest` lanes run in the weekly scheduled run and on manual dispatch; `rust nextest`
also runs on a PR that changes its own inputs (job-inputs `nextest`).
`fuzz-compile` builds every fuzz target and runs the eight bounded seed replays
on ready PRs and scheduled runs. A draft can skip it when the event-base selector
verifies that the tested merge tree changes only unrelated inputs. Changes to
the fuzz workspace, local dependencies, shared Cargo inputs or CI wiring run the
complete lane. An ambiguous diff also runs the complete lane.
Per-head tests run on the PR's merge tree, as `rust tests` did. The single `ci-ok` aggregate waits on both selectors
(`job-inputs` and `container-inputs`), every selected lane, `worker check`, the
SBOM dry-run and standalone database jobs. Both selectors and lint must always
succeed; a heavy lane may skip only when selection explicitly deselects it.
A job added to `check.yml` should go into `ci-ok`'s `needs:`, result env and
result evaluation. Advisory `container smoke` is exempt because the SBOM job
gates image security.

#### Tree-identical reuse on main

A commit is identified for CI by its content. A push to `main` attests `ci-ok`
from a PR run instead of re-running the suite only when the workflow verifies
all of these itself (`scripts/ci/tree_reuse.py`, run by `job-inputs`):

1. The pushed commit is a squash whose parent is the push's previous tip, and
   its tree (`git rev-parse <sha>^{tree}`) equals the merged PR's final head
   tree. That head contains the previous tip, so the PR run's merge ref had
   the same tree. Workflow files are part of the tree.
2. The newest `check.yml` run on that head belongs to that PR into `main` and
   ran the full suite (see [Verification on GitHub Actions](#verification-on-github-actions)):
   its latest attempt lists every required job and coverage shard exactly once,
   all passed in that attempt (no partial re-run, no skipped required job), and
   `ci-ok` ran `Attest full required suite for tree reuse`.
3. `ci-ok` keeps its name and `needs`, prints and summarizes the source commit,
   PR, run id and attempt and both trees, and fails on an incomplete record.
4. Any mismatch, missing run, fork PR or lookup error runs the full suite. A
   squash whose base moved has a different tree; merge-group runs never reuse.

On a reuse, `check`, the test lanes and the SBOM dry-run skip. `job-inputs`,
`container-inputs`, `ci-ok` and the advisory `container smoke` of the exact
`main` build still run. `worker check` passes by its fast path, so its audit,
typecheck and tests come from the source run. Secret scanning and the
post-merge staging deploy and smoke are unchanged. A scheduled full run on
`main` every Sunday at 04:09 UTC catches environment drift.

When an SBOM retry cannot find its own attempt's handoff, use the
[producer-rooted retry plan](docs/ci-security.md#recover-a-missing-sbom-handoff-on-a-check-retry).

The PR-only `prior revision database compatibility` job gates `ci-ok` for
schema, migration, grant and lane inputs. It upgrades a disposable copy of
the merge-base database with both candidate migration chains, the web
contract and grants. The merge-base CLI verifies privileges and restores a
populated archive. The runtime login reads raid evidence and leases a
schedule through merge-base stores. The web reader queries contract metadata.
The verifier preserves the prior matrix and effective privileges and admits
only new objects. The job proves an additive change works and checks the
specific finding after a synthetic revoke. Its summary records both revisions.

The smoke uses synthetic data and the merge-base archive format. Coverage is
limited to the listed queries, restore and catalog privileges. Update a stale
branch to include newly merged migrations in the test. Merge groups skip it.

Deterministic quality gates (per-PR advisories HARD, ast-grep and Semgrep
HARD, required voice synthetic, test-target inventory HARD) run as steps of
the `check` lane on standard GitHub-hosted `ubuntu-latest`; see
[`docs/quality-gates.md`](docs/quality-gates.md). Patch coverage (HARD) runs
sharded across `coverage-plan`, the `coverage-shard` matrix (with per-shard
disposable Postgres services and ignored database-backed tests) and the
`patch-coverage` merge. New checks start in WARN (report, never fail) and flip
to HARD only with their backlog burned down.

Every Rust setup step in `check.yml` installs the exact version from
`rust-toolchain.toml`, including fmt/clippy components where required. Do not use
floating `stable`: Cargo still follows the repository pin, so differing versions
can cause component-install conflicts before fmt runs. The offline workflow
policy suite pins all ten installers to the repository version; bump them and
the toolchain and builder-image pins together.

### Nightly test partitions

`nightly.yml` runs on Tuesdays at 03:17 UTC and on manual dispatch, with 180 minutes
per heavy job. The Sunday `check.yml` run includes the workspace advisory scan.
The benchmark also runs on its watched PR paths, including root `Cargo.lock`.

- `sweep-plan`: generate the command reference, compile Cargo's default workspace
  test selection (`--no-run`, including ordinary examples), and discover each
  libtest target's original runnable inventory with the existing substring skips.
- `sweep-partition`: six deterministic partitions, at most two in parallel. Each
  re-discovers the same workspace/feature inventory and executes exact subsets
  within binaries, including the bot binary, with one test thread per disposable
  database. Duplicate names in different targets are separate identities. Unknown,
  missing, duplicated or empty expected execution fails rather than passing.
- `sweep-guarded`: the original guarded-URL routes and dedicated backup proofs,
  including the CLI build and scratch prerequisites, still executed serially.
- `sweep-docs`: workspace doctests with the plan's original include-ignored/skip
  semantics, followed by `cargo doc --workspace --all-features --no-deps --locked`
  under `RUSTDOCFLAGS=-D warnings`.

The `nightly ignored tests and docs` aggregate requires the selector, plan, all six
partitions, guarded suites/backups and docs. It compares exact-source-SHA receipts
against the complete/disjoint plan; a failed, cancelled, missing or skipped
selected job cannot pass. Matrix fail-fast is disabled. Plan and receipts are
seven-day run artifacts, not executable build downloads. Artifact names are stable
within one workflow run so failed-job reruns can reuse successful producers;
rerun producers replace their own artifact, and SHA/plan-digest checks still apply.
Native test processes
retain their package working directory; the partition helper does not use
nextest's per-test process isolation or llvm-cov's failure-tolerance flags.
Each invocation uses a fresh libtest `--logfile` for exact status/name evidence,
independent of inherited child stdout/stderr. Console diagnostic bytes still stream
unchanged, including non-UTF-8 output. Only the closing harness summary supplies
summary/count evidence; earlier summary-looking child lines are diagnostics.
The successful closing summary/counts and process exit remain mandatory.
Missing, empty, duplicate, failed, ignored or unknown result records fail closed.
The nightly partition workflow exercises this deprecated flag on the pinned Rust
toolchain; recheck its protocol when upgrading rather than falling back to parsing
mixed console output.

Verify sweep changes by dispatching nightly on the candidate ref. Record the
source SHA, time and headroom per job, aiming for at most 35 minutes per leg.
Offline contracts run in the existing source-level CI suite:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/ci -p 'test_nightly_partition*.py' -v
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_nightly_routing.py' -v
```

### Issues

Use an issue form: bug report, feature request, enhancement or documentation
issue. Blank issues are off.

## Releases

Production promotion follows the [production deploy workflow](docs/production-deploy.md).
Tagging and publishing release notes follow the digest workflow below.

The daily `daily-digest` workflow tags the live production commit with a
stable CalVer version `vYYYY.MDD.P` (for example `v2026.1101.0`) when
production has moved forward since the last digest, and publishes a GitHub
Release from Conventional Commit subjects. The shared releaser in
`TogetherWeOwn/.github` (`actions/calver`, `live-digest` policy) cuts it, at
most once a day, so `P` stays 0. Deploys never create version tags.
There is no release PR or freeze. One digest tag covers the whole repository,
not one release per crate. Legacy `vYYYY.MM.DD` and `vX.Y.Z` tags stay as they
are. See [`docs/releases.md`](docs/releases.md) for repair and dry-run
dispatches. Never tag or release by hand.

Release notes use the [Common Changelog](https://common-changelog.org/)
categories, in its order: **Changed** (`perf`, `revert`), **Added** (`feat`),
**Fixed** (`fix`, `security`). The digest adapter passes the
`changelog-sections` from `release-please-config.json` to the shared
releaser; `chore`, `docs`, `test`, `ci`, `build`, `refactor`, `style` and
`deps` stay out of the notes. Each squash-merged PR title becomes one
entry, so write it for a reader of the release notes: imperative mood, one
user-facing change.

Release tags use the UTC date the release was planned. Cargo package versions
stay at `0.4.0`; `feat!` and `BREAKING CHANGE` still appear in the
breaking-changes notes but never choose a version bump.

## Verification on GitHub Actions

Push the PR branch to run [`check.yml`](.github/workflows/check.yml). `ci-ok` is
the aggregate CI verdict: both selectors, lint and every selected lane must pass.
A lane deselected by the selectors is not a missing prerequisite.

### Pre-push checklist

Run `npm ci --prefix wrangler --include=dev` to install the tracked pre-push
hook as part of Worker setup. Install Gitleaks before pushing. Push normally,
without `--no-verify`. Run `scripts/prepush` to check a clean, committed branch
before pushing: it diffs against the merge base with `origin/main`, scans new
commits with the base branch's Gitleaks policy, parses changed Python as Python
3.11 when `ruff` is installed, runs the affected Rust checks and the Worker
checks (formatting, bindings, types, unit tests, staging dry-run bundles).

### Rust checks

Generate the ignored command reference before compiling tests or running clippy (`--controller` is only for the persistent controller):

```sh
python3 scripts/generate_command_reference.py --controller
cargo clippy --workspace --all-targets
```

For documentation changes, use:

```sh
git diff --check
python3 scripts/check_docs_index.py --json
```

### Database tests

Tests run only on the disposable `agent-testdb` service or a CI Postgres service
container aliased as `agent-testdb:5432`, **never staging or production**. The
shared guard refuses loopback URLs even with CI flags set. Do not
use `DATABASE_URL`, application credentials, credential fallbacks, or libpq
`PG*` connection variables. A configured connection/setup failure must fail the
test, not skip it.

#### Actions database lanes, not a local mirror

The `rust tests`, ignored database and coverage lanes in `check.yml` provision
disposable Postgres and their test environment on GitHub Actions. Push the PR
branch and link the exact-head run and failing/passing job; do not run the legacy
`python3 scripts/local_testdb.py test` CI mirror. Its per-checkout Docker Rust
target volumes are not an approved local build cache. Do not substitute
`local_testdb.py exec` to run the same suite in pieces.

Existing Docker volumes and containers are not permission to reuse the harness.
Retirement/cleanup belongs to the operator after exact resource identification
and verification that no active checkout or container references them; never
prune another checkout's volume or delete evidence as part of a docs change.

#### Focused database failure reproduction

Only a single failing test or crate may be reproduced under the
[focused execution policy](#focused-failure-reproduction-only). If its approved
sandbox cannot reach a disposable service with the guarded identity below,
reproduce on Actions instead; never relax the guard or use a live database.
An authorized disposable service uses one empty `two_bot_test_local` bootstrap,
owned by `agent_test` (empty password, `CREATEDB` permission), with
`TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_local`.
This describes fixture setup, not permission to start a local full-suite runner.

Reproduce `voice_heat_expiry_parks_without_table_access` on the disposable
Actions Postgres service unless the approved local fixture can create and drop
the temporary test role and `SET ROLE` to it. `CREATEDB` alone is not enough;
do not change runtime grants or elevate the local fixture to run this test.

The shared guard requires `postgres`/`postgresql`, literal `agent_test:@`, an
allowlisted host, explicit port 5432, and a lowercase `two_bot_test_*` database
name (1–63 bytes, letters/digits/underscores, no trailing underscore). It refuses
credentials, query overrides, fragments, encoded/ambiguous targets, sockets,
and inherited libpq connection settings. SQLx's pgpass fallback is disabled.
The name is a **bootstrap**, not permission to reset that database.

New slices use `crates/testsupport` through a **dev-dependency only**, with the
workspace's release version:

```toml
[dev-dependencies]
two-bot-testsupport = { path = "../testsupport", version = "0.4.0" } # x-release-please-version
```

```rust,ignore
use two_bot_testsupport::TestDatabase;

#[tokio::test]
async fn persists_a_row() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test bootstrap required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await.expect("create migrated fixture");
    // Exercise the store using db.pool(). No hand-written guard or reset DDL.
    // Use db.independent_pool().await for multi-worker/restart assertions;
    // close peer pools before closing the fixture.
    db.close().await.expect("verify teardown");
}
```

Each fixture creates a unique database, applies the supplied migrations, and
closes/drops only that owned database. Migrations and all fixture connections,
including independent pools, enforce a five-second SQL statement timeout. Only
the teardown admin session gets a finite 30-second `DROP DATABASE` budget, since
Postgres can wait for a forced checkpoint on a loaded test service. That timeout
is set and the drop is executed on the same acquired connection. The bootstrap
is never migrated or dropped. Call `close().await` explicitly so teardown errors
fail the test;
`Drop` provides only best-effort cleanup while a Tokio runtime remains alive.
Migration failures clean up immediately. Cancelling explicit close detaches
teardown rather than cancelling it, but the runtime must stay alive. Do not rely
on panic/runtime shutdown cleanup. The lifecycle test proves concurrent
isolation, failure/cancellation cleanup, and the held-lock timeout.

Feature-gate store tests with `#![cfg(feature = "db")]`, but do not mark new
DB suites ignored. The normal CI integration step already supplies the single
`two_bot_test_ci` bootstrap and runs integration targets, so new slices need no
new `createdb` name, URL variable, or bespoke workflow step. Website contracts,
internal actions, and leveling are migrated; older suites retain their existing
explicit opt-ins until migrated separately.

The `wrangler/` Worker/DO wrapper has its own `npm ci`, `npm run typecheck`
and `npm test`. The `worker check` lane in `.github/workflows/check.yml` also
runs `npm audit --audit-level=high --include=dev --json` from `wrangler/` before
installation on full Worker runs, including full main and scheduled runs.
A draft or out-of-date PR limited to verified regular Rust source additions
or edits uses the standalone environment allowlist test when those files
have no other Worker test readers. Ready heads eligible for tree reuse run
the full Worker suite so an identical `main` tree can reuse the required results.
The audit checks the committed lockfile, including dev tooling, and prints
npm's machine-readable JSON report in the CI step log. High or critical
advisories and registry errors fail the lane and therefore `ci-ok`;
low/moderate advisories remain visible but do not fail it. There are no audit
suppressions. Fix new high/critical findings before merging; any proposed
exception needs an explicit tracking note and expiry, not a silent ignore.

Use the selected Actions `worker check` job for audit and Worker-suite evidence,
not a local `npm ci`/typecheck/test CI mirror. Its offline fixtures in
`scripts/ci/test_worker_npm_audit.py` stub npm and check the workflow command's
exit-status and JSON-log propagation; the audit
queries the registry's current advisories. Reproduce one failing fixture only
under the focused execution policy above. Audits detect known advisories, not
every supply-chain compromise.
Never commit secrets, `.env` files or `target/`. See [README.md](README.md) for
the full service reference.

### Secret-scan allowlists

The required `gitleaks` check scans the full history reachable from the PR head.
On a pull request or merge queue it applies the base branch's `.gitleaks.toml`
and `.gitleaksignore`. PR-validation dispatches use only fetched `main` policy,
with a validated ref resolved once to an immutable commit for both files; a
missing trusted base fails closed. All scans ignore inline `gitleaks:allow`
comments, so a PR cannot allowlist its own leak. If a change legitimately needs a
new allowlist entry, merge that entry first as a small, separately reviewed PR;
the next scan honours it. Push-to-main scans use the repo's own files. Run
`GITLEAKS_BIN=<path> .github/scripts/test-gitleaks-scan.sh` to repeat the offline
self-test the `gitleaks` job runs. The scanner archive is pinned by SHA-256 in
`supply-chain.yml`; bump `GITLEAKS_SHA256` from the release's
`gitleaks_<version>_checksums.txt` together with `GITLEAKS_VERSION`.
