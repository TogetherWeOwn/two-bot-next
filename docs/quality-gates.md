# Quality gates

Deterministic CI gates (no reviewer needed). WARN reports without failing;
HARD fails the PR. Gates run in their designated lanes in `check.yml` on the
standard GitHub-hosted `ubuntu-latest` runner. Patch coverage is sharded: `coverage-plan` selects the
legs, the `coverage-shard` matrix runs them alongside per-shard disposable
Postgres services, and `patch-coverage` merges and gates — rather than the
lint-only `check` lane. The two workspace sweeps each run as six exact-name
libtest partitions, one per sweep shard; the merge fails unless every
partition of each sweep reported once.

Check's `job-inputs` job uses the selector from the PR event's base commit.
It verifies the tested merge commit and classifies a single diff against the
common ancestor, so base changes that affect the candidate also select their
suites. Missing history, deletions, file type changes, shared CI or dependency
inputs, and unknown paths select every applicable lane. Main pushes, merge
queues, scheduled runs, and manual runs use the full applicable plan.

Migration numbering, checksum and Squawk checks run in `job-inputs` before
selected suites acquire runners. The prior-revision database proof compares
the common ancestor with that same PR merge commit. Ordinary Markdown changes
skip the workflow fixture module except for the CI speed rollout guide that
module checks.
The remaining source-level fixtures, docs checks, and required contexts still
report. Worker docs and Rust content dependencies retain their existing
checks. `ci-ok` accepts a skipped lane only after a successful selector
explicitly deselects it.

- Python intake (HARD) runs in `check` on PRs, merge-queue runs and pushes.
  It compares stdlib intake calls in `scripts/` and `.github/scripts/`
  against the checked-out base. Test files are exempt. It caps direct calls,
  imports and other references separately for each API and file, carrying
  allowances across file renames. Refactors and argument edits keep existing
  allowances. New uses must call `scripts/script_intake.py`. An uninspectable
  changed script fails the gate.

- Patch coverage (HARD): `cargo llvm-cov --workspace --lib --bins --tests
  --features two-bot-core/db -- --include-ignored` plus
  `scripts/ci/check-patch-coverage.py` requires 80% line coverage over the
  lines the PR adds. Measurement uses the coverage shards' disposable
  Postgres services and test databases so ignored database-backed tests can run.
  Non-ignored tests run at full parallelism; ignored tests run serially
  (`--test-threads=1`): the ignored stores share tables and locks, so
  parallel runs race. The reference-docs regen is skipped: it rewrites
  committed docs and must never run in CI. Suites whose
  guards accept only the `agent_test` database are re-measured with their
  accepted URL (`cargo llvm-cov --no-report` per suite, merged with a final
  `cargo llvm-cov report --workspace --lcov` — without `--workspace` the
  report scopes to the root package only and exports an empty report): the
  channel-moderation, feeds-store,
  legacy-verify and staging-migrate suites under the exact `agent_test` URL,
  the internal-events, raid-list and reengagement-list suites under the
  empty-password form, and member-moderation behind `MEMBER_TESTDB`.
  Shortfalls and missing or empty reports fail the PR. Diff paths Git
  C-quotes (non-ASCII or escaped file names) are decoded to the same
  repository-relative names the LCOV report uses, so they count like any
  other changed file; a diff header the parser cannot read fails closed
  instead of dropping the file from the denominator. The legs run in their own
  sharded jobs so the unit-test signal and the coverage verdict fail
  independently, each legs step uses `always()` so a failure never suppresses
  coverage output, and the merge refuses anything but exactly N-of-N valid
  shard reports. The merge converts absolute container `SF:` paths to
  repository-relative paths with `--source-root /__w/two-bot-next/two-bot-next`;
  its own checkout root and already-relative paths are also accepted. Unknown
  absolute roots and parent traversal fail closed, rather than silently
  producing an uncovered verdict on the host runner's different checkout root.
  Shard uploads overwrite the same shard's earlier artifact on a failed-job
  retry. Each artifact carries an identity file that binds its LCOV bytes and
  shard index to the checkout SHA, selector outputs and full coverage matrix.
  The merge requires a matching report and identity file for every planned
  shard. A retained shard from an earlier attempt can satisfy the merge when
  those inputs still match. The `sweep-nonignored` and `sweep-ignored` legs are the gating test runs
  (`--no-fail-fast`; a failure fails the shard after the LCOV upload). The
  ignored-db lanes keep exact-URL fixtures and the plain 60 s lifecycle
  budget run. A build or report-generation failure fails this gate. Each shard probes the
  compiler cache before measurement with a 30-second limit. If its backend cannot
  start, the shard warns and clears `RUSTC_WRAPPER` so the same coverage commands
  compile directly; no test or report is skipped. Cache installation and checksum
  verification remain mandatory. Cache statistics are advisory and unavailable
  on this fallback path, not a zero-percent hit-rate measurement.
- Dependency advisories (HARD): the `cargo-deny` step (`check all`, which
  includes advisories) runs on every PR, not only Rust-selected ones. It
  passes `--workspace` so the graph covers every member crate, not only the
  root package.
- Request-path unwrap (HARD): the local `sgconfig.yml` runs the request-path
  `.unwrap()` rules (`no-unwrap-request-paths` for direct calls plus
  `no-unwrap-request-paths-in-macros` for `unwrap` inside macro token trees,
  which the base pattern cannot see), and
  `scripts/ci/check-unwrap-request-paths.py` fails the
  PR when the diff adds a hit. The six shared Rust detectors from
  TogetherWeOwn/paperclip-ops-tooling `quality/meta-only/` at source commit
  `a10103b5f8c9846b8d12cc2d19c7bc2246d12349` stay advisory (WARN): they flag
  byte-based UTF-8 splitting, dropped `wait_for` futures, erased `map_err`
  causes, wildcard errors collapsed to `AccessDenied`, and process-global env or
  metrics access in tests. Only findings on added lines fail or warn; the
  unwrap backlog remains in `docs/unwrap-backlog.md`. Thanks to the shared
  tooling contributors.
  The corresponding Rust review checklist is available at the same source commit
  ([`rust-bot.yaml`](https://github.com/TogetherWeOwn/paperclip-ops-tooling/blob/a10103b5f8c9846b8d12cc2d19c7bc2246d12349/quality/meta-only/checklists/rust-bot.yaml));
  it is review guidance with fail-unknown evidence rules, not an automated CI gate.
- Test schema allocation (HARD): the same ast-grep step rejects added
  `CREATE SCHEMA` lines in Rust test files and inline tests outside testsupport.
  Use `two_bot_testsupport::create_test_schema` with the fixture's existing
  disposable executor. The caller still owns the search path, setup and teardown.
  Keep DDL that a migration or schema-behavior test specifically exercises in
  its SQL fixture, loaded with `include_str!` or `sqlx::migrate!`.
- Semgrep Rust rules (HARD): vendored `.semgrep/rust-warn.yml` (local rules
  only, no registry) fails the PR on newly added `todo!`/`unimplemented!`,
  empty `.expect("")`, `panic!` in non-test code or `process::exit` in
  library code. Pre-existing hits are grandfathered below, not deleted.
  Empty `.expect("")` is covered twice: `rust-empty-expect` for direct calls
  plus `rust-empty-expect-in-macros` (text regex, for `.expect("")` inside
  macro token trees such as `vec![x.expect("")]`, which the base pattern
  cannot see); the gate reports the macro hit on the call end line and drops
  it when the base rule already covers the line, so there are no double
  reports. Because the macro rule scans source text, it ignores comment-only
  `//` and `///` lines via an anchored `pattern-not-regex`; a trailing `//`
  on a code line can still match, as can `/* */` block comments and raw
  strings, which is the accepted tradeoff of covering macro token trees.
  There are no such hits in the tree today.
- Squawk migration lint (HARD; `dropping-object` WARN):
  `scripts/ci/check-squawk-migrations.py` flags risky statements in changed
  migration files only. `adding-required-field`, `creating-index`,
  `adding-check-constraint`, and `changing-column-type` findings fail the PR
  under `--strict`; `dropping-object` remains advisory because coordinated
  removal still requires a final `DROP TABLE` or `DROP COLUMN`. Broken tooling
  fails so blindness cannot hide. Two exact transactional event-store indexes
  have documented statement-specific waivers; see `docs/migrations.md`.
- Voice synthetic required (HARD): `voice-synthetic.yml` fails when the
  staging test-bot token is missing unless explicitly opted out; see
  `docs/voice-synthetic.md`.
- Test-target inventory (HARD): `scripts/ci/check-test-inventory.py` fails
  when a test or fuzz target is built by no CI job; exemptions carry a reason
  in the script. Ignored integration targets need executable routing
  evidence in a `run:` command (an explicit `--test <name>` argument, or an
  explicit target-list loop); a name mentioned only in display text, an
  `env:` value, a comment, an `echo` or a `--skip` argument is no route.
- Floor guard (HARD): `scripts/ci/check-floor-guard.py` fails when a diff
  adds a checker waiver, adds a test skip, deletes a test file, drops
  assertions from test code, or lowers a number in `CONSTRAINTS.md`. Two
  waivers are allowed: a database ignore that names the agent test DB (or a
  disposable test database) in an integration target or a crate `src` tree,
  and a row in the `CONSTRAINTS.md` Exceptions table. `#[expect(...)]` and
  `cfg_attr(..., allow/expect/ignore)` count as waivers. The
  guard reads that table from the base branch, so a PR cannot exempt itself.

## Changed-line mutation testing

The Rust lane runs in WARN on GitHub Actions pull-request heads. It checks
the existing job selector and uses the merge-base diff. Pure deletions and
renames add no candidates. Pinned `cargo mutants --in-diff` discovers edits
in `src/` and `crates/*/src/`. The lane runs edits contained in added lines.
It first verifies the unmutated baseline. Then it runs the affected package's
non-ignored Cargo tests serially with all features and disposable Postgres.
Unviable edits are unsupported. Timeouts, excess work and incomplete reports
are infrastructure errors. Receipts distinguish outcomes without publishing
mutant source or test output. The small fixture covers killed and surviving
mutants, a failing baseline, and scope. Review exact-head fixture and
representative PR receipts before making the check required.

The Python lane also runs in WARN. It uses the same merge-base diff for
`scripts/` source, and a pinned Python runtime to mutate comparisons,
boolean expressions and arithmetic on added lines. For each source file
with an explicit offline unittest binding, it runs that suite against a
disposable checkout and then reruns it for each candidate. Files without
an offline binding, edits without a supported operator and suites that
execute zero tests are reported as unsupported. The Actions fixture also
checks that an unchanged operator stays outside the sample.

The Worker lane also runs in WARN for added TypeScript lines under
`wrangler/src/`. The locked Babel TypeScript parser locates comparison,
standalone logical, arithmetic and boolean edits. It excludes chained
logical operators to preserve grouping. The lane uses the Worker Node test
entry point with a counts-only reporter in a disposable snapshot. The
reporter excludes file-only passes, and cancelled tests give an infrastructure
verdict. The fixture covers an empty test
file along with strong, weak and failing assertions. Unsupported edits and
failed measurements have their own verdicts.
The Worker suite has four minutes per execution and the lane records partial
results with an infrastructure error if it reaches its 22-minute budget.

Before making the lane required, collect exact-head WARN receipts for
representative PRs in all three languages. Check that real suites run,
database-backed Rust coverage is accounted for, and the engine jobs complete
within their budgets. The required check must use reviewed gate policy and
fail closed on missing or incomplete measurements. Fixture coverage of the
HARD exit codes is one part of that evidence.

## Scanner dependency triage

The hash-pinned `scripts/ci/semgrep-requirements.txt` targets CI's CPython 3.11
on Linux x86_64 in the Bookworm job container, not the bot or Worker runtime.
Certifi 2026.10.19 fixes [GHSA-6q48-6c7w-9gw2](https://github.com/advisories/GHSA-6q48-6c7w-9gw2);
the pin stays at or above that release (2026.10.23 as of the 2026-11-01
regeneration below).
After the hash-checked install, the HARD Semgrep step runs
`python3 scripts/ci/check-semgrep-trust-store.py` against that installed
`certifi.where()` bundle before scanning. It rejects the compromised emSign ECC
Root CA - G3 by its DER SHA-256, not its name, version or PEM formatting. Missing,
invalid or empty bundles fail closed. The command is offline/read-only and emits
JSON (`semgrep-trust-store.v1`): exit 0 is clean, 1 is a compromised anchor, and 2
is an unavailable bundle, with `code`, `retryable` and `next_action` fields.

Rerun the offline negative-case and CI-wiring regressions with:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/ci -p 'test_semgrep_trust_store.py' -v
```

The public-certificate fixtures `scripts/ci/fixtures/emsign-g3.pem` and
`isrg-x1.pem` are copied verbatim from the certifi 2026.7.22 wheel (SHA-256
`62f22742b58a1a33014a2b6b706588a8d7e2a88ae7bd1a6ebe8c992928483775`).
They contain no private keys. The old G3 anchor is the negative case; ISRG Root X1
is the unaffected positive control. Tests pin both certificate identities and
run the actual checker against both, separately and as a mixed bundle. Use
`python3 scripts/ci/check-semgrep-trust-store.py --bundle PATH` to replay a bundle;
CI always uses the default installed bundle so reverting the dependency pin
restores G3 and fails the required lane. This is a targeted trust-anchor regression,
not a general Python dependency advisory audit.

Rechecked on 2026-12-01. Semgrep 1.187.0, the latest release, keeps the same
constraints as the locked 1.183.0. All eight Dependabot alerts remain open
against the CI lockfile.

| Package | Semgrep constraint | Patched minimum | Open advisories | Upstream tracking |
| --- | --- | --- | --- | --- |
| `mcp` | `==1.29.0` | `1.30.0` | [GHSA-qx49-fqc8-xw99](https://github.com/advisories/GHSA-qx49-fqc8-xw99) (high), [GHSA-w4fh-qvv9-3v23](https://github.com/advisories/GHSA-w4fh-qvv9-3v23), [GHSA-5h93-6whr-6q8j](https://github.com/advisories/GHSA-5h93-6whr-6q8j), [GHSA-rwrf-2pqf-9j8j](https://github.com/advisories/GHSA-rwrf-2pqf-9j8j), [GHSA-84m7-p3x7-pcfv](https://github.com/advisories/GHSA-84m7-p3x7-pcfv) (four medium) | [semgrep/semgrep#11992](https://github.com/semgrep/semgrep/issues/11992) |
| `opentelemetry-api` | `~=1.37.0` | `1.45.2` | [GHSA-xcq7-p3pf-p88h](https://github.com/advisories/GHSA-xcq7-p3pf-p88h) (fixed in `1.45.1`), [GHSA-mf5v-w3w3-f6cg](https://github.com/advisories/GHSA-mf5v-w3w3-f6cg) (fixed in `1.45.2`), both medium | [semgrep/semgrep#12018](https://github.com/semgrep/semgrep/issues/12018) |
| `wcmatch` | `~=8.3` | `11.2` | [GHSA-53pm-wgxf-c6qf](https://github.com/advisories/GHSA-53pm-wgxf-c6qf) (medium) | [semgrep/semgrep#12098](https://github.com/semgrep/semgrep/issues/12098) |

On the CI target, `uv pip compile` with `semgrep>=1.183.0` and each patched
minimum individually is unsatisfiable. Resolving all three patched minimums
with any Semgrep version is also unsatisfiable because every Semgrep release
with a compatible wheel requires `wcmatch` below 9. Keep the alerts open
and retain Semgrep's dependency constraints and wheel hashes.

Regenerating the lockfile (CPython 3.11 / Linux x86_64, Bookworm glibc):

```sh
SCRATCH="${SCRATCH:-$(mktemp -d)}"
mkdir -p "$SCRATCH/wheels" "$SCRATCH/installed"

# 1. Resolve the newest Semgrep-compatible graph. The certifi floor keeps the
#    GHSA-6q48-6c7w-9gw2 fix even if an older Semgrep is ever resolved.
printf 'semgrep\ncertifi>=2026.10.19\n' > "$SCRATCH/in.txt"
uv pip compile --python-version 3.11 --python-platform x86_64-manylinux_2_36 \
  --only-binary :all: --no-emit-index-url \
  "$SCRATCH/in.txt" -o "$SCRATCH/versions.txt"
# Keep only the bare name==version lines as the download input.

# 2. Download the exact wheels. Bookworm ships glibc 2.36, so cap the
#    manylinux tiers there or pip plans wheels CI cannot install.
python3 -m pip --isolated --disable-pip-version-check --no-cache-dir download \
  --only-binary=:all: --python-version 3.11 --implementation cp \
  --abi cp311 --abi abi3 --abi none \
  --platform manylinux_2_17_x86_64 --platform manylinux_2_28_x86_64 \
  --platform manylinux_2_31_x86_64 --platform manylinux_2_34_x86_64 \
  --platform manylinux_2_35_x86_64 --platform manylinux_2_36_x86_64 \
  --platform linux_x86_64 \
  --requirement "$SCRATCH/versions.txt" --dest "$SCRATCH/wheels"

# 3. Emit one --hash per package: SHA-256 of the downloaded wheel for a changed
#    version. For an unchanged version keep the existing hash: packages with
#    several manylinux tiers (and protobuf, which also has a pure wheel) make
#    an off-CI download pick a different tier than CI's pip.
# 4. Cross-check every emitted hash against the PyPI JSON metadata for that
#    release, then replay the CI install itself with a CPython 3.11
#    interpreter (for example `uv python install 3.11`):
python3.11 -m pip --isolated --disable-pip-version-check --no-cache-dir install \
  --only-binary=:all: --require-hashes \
  --requirement scripts/ci/semgrep-requirements.txt --target "$SCRATCH/installed"
PYTHONPATH="$SCRATCH/installed" python3.11 scripts/ci/check-semgrep-trust-store.py
```

Use this environment only for the existing one-shot `semgrep scan` with
vendored rules. The scan leaves the MCP client and server, including Streamable
HTTP and SSE, and the instrumented inbound HTTP service paths unused. The
`wcmatch` advisory concerns path matching and remains open alongside the MCP
and OpenTelemetry alerts. CI maintainers must recheck constraints on the
next Semgrep release and whenever the scanner invocation or advisory scope changes,
and upgrade as soon as upstream publishes a compatible graph.

## Semgrep backlog (30 `panic!` hits, grandfathered until 2027-01-15)

Grandfathered on the HARD promotion: these pre-existing hits stay silent
(the gate only fails on lines the diff adds) until 2027-01-15. Work them
down or renew the date with a reason; never silently delete the list to get
green. Counts below are the pinned snapshot; re-pin with real semgrep
output if they drift.

- `crates/bot/src/gateway.rs`: 0 (converted: test assertion fallbacks now `assert!(matches!(…))` with message guards, plus three `assert!(false, …)` single-line fallbacks; identical messages, no `panic!` macro left)
- `crates/core/src/onboarding.rs`: 0 (converted: test assertion fallbacks now `assert!(matches!(…))` plus content `if let` checks; identical messages, no `panic!` macro left)
- `crates/bot/src/backup_cli.rs`: 3
- `crates/discord/src/voice_rooms.rs`: 3
- `crates/core/src/rsvp_store.rs`: 2
- `crates/cutover/src/parse.rs`: 2
- `crates/cutover/src/voice_config_apply.rs`: 2
- `crates/testsupport/src/lib.rs`: 2
- `crates/bot/src/dispatch.rs`, `gateway_failure.rs`, `logging.rs`,
  `ops_http.rs`, `crates/core/src/backup/s3.rs`,
  `channel_moderation_store.rs`, `community_store.rs`,
  `disable_preflight.rs`, `game_activity_store.rs`, `inactivity_store.rs`,
  `internal_actions.rs`, `presence_store.rs`, `settings.rs`,
  `voice_rooms.rs`, `crates/cutover/src/privacy.rs`, `staging_migrate.rs`: 1 each
