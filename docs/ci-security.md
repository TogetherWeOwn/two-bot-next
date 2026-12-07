# CI security gates

`ci.yml` has one required check, `Check`, an aggregate over every other job.
`Lint` runs rustfmt, clippy, rustdoc, cargo-deny and the `Secret<T>` Debug guard
(`scripts/check-secret-debug.py`). All workflows default to `permissions: {}` and
declare job-specific grants. Every checkout sets `persist-credentials: false`.
Untrusted PR metadata travels through environment variables, never interpolated
into shell source. The [public-hosted runner contract](#public-hosted-runner-contract)
covers runner selection.

## Audio-receive policy

Only `crates/music-audio` and `music-worker` may use crates.io `opusic-sys = "=0.7.9"`,
`opusic-c = "=1.6.1"`. The music worker alone links the send-only libdave bindings. Songbird and davey stay banned workspace-wide.
No `ci.yml` job runs the ELF inspection now. It checks the locked Linux release or the `/music-worker` entrypoint copied from the built image.
Link bundled Opus statically. Run `python3 scripts/ci/check_audio_receive.py --music-worker-binary PATH`
on the unstripped executable before copying the same bytes into the runtime image.

The worker's `#![cfg(test)]` module in `src/tests.rs` decrypts only synthetic RTP packets.
The worker sets `self_deaf=true` on every Discord voice-state update.
Launch requires a staging test with two people speaking and zero incoming frames received or decoded.
The worker's ELF may use the runtime loader only through `music-worker-dave`, from one call site, and it may name no shared object besides
the pinned `/opt/dave/lib/libdave.so` and its own `NEEDED` libraries, which must be bare names (the raw-byte name scan is a heuristic,
since Rust literals run together). It may carry no `AUDIT`, `DEPAUDIT`, `FILTER`, `AUXILIARY`, `RPATH` or `RUNPATH` tag, and its one
`PT_INTERP` must be exactly `/lib64/ld-linux-x86-64.so.2`. In source, only `music-worker-dave` may use the loader. Its release sources
have one unaliased `libloading` import and one path-free constructor, `Library::new(LIBDAVE)`, with `LIBDAVE` the pinned path and named
nowhere else. They have one symbol lookup, which takes only literal names from the audited export list. Other loads live only in files
that open with `#![cfg(test)]` or `#![cfg(debug_assertions)]`, and no release profile may enable debug assertions. Only that crate may depend on `libloading`.
No workspace source and no worker ELF may name the libdave decryptor (`daveDecryptor*`), so no symbol lookup can reach it.
Inbound datagrams are read into a 75-byte buffer: enough to recognize control traffic, so at most 75 bytes of any media are copied.
The product promise remains "never listens to, receives, records or transcribes anyone's voice".

## CodeQL

CodeQL runs through GitHub's default setup, not a repository workflow, and both
the org and repository rulesets require its code-scanning results at
`high_or_higher`. The former advanced-setup `CodeQL` workflow and its
`Trusted CodeQL` check no longer exist.

## Staging deployment

Staging deployment is governed by `deploy-staging.yml`. Consult the workflow
at the relevant ref for its triggers; a merge is not evidence of deployment,
readiness, activation or qualification. Verify completed qualifying evidence
for the intended exact `main` SHA. If it is absent, keep promotion held and
follow the separately authorized [qualification/recovery procedure](staging-rollout-gate.md#full-window-workflow-and-recovery-semantics).
A skipped job is not deployment, protected-environment or E2E success; no
alternate manual deploy route is authorized.

CISO accepted the prior disabled CI-only scope in TOG-10958 and TOG-11179 plan
revision 2. This re-activation ships as a reviewed workflow PR with exact-head
green `Check` and an independent Code Reviewer pass
(the reviewer decides whether CISO review is also needed). The frozen
31-occurrence baseline and independent exact-head green-CI review and
non-author squash-merge gates remain. The staging control secret is already
provisioned (TOG-12030); no credential creation or rotation is included here.

The offline workflow regression uses pinned PyYAML 6.0.3, rejects duplicate
keys, inventories every workflow/job, requires the staging `deploy` job to
carry no job condition while keeping the `staging` environment scope, the
explicit `ubuntu-latest` runner for job `deploy`, and the fenced `release_fence`
dispatch shape, rejects statically-disabled steps that would report success
without deploying, and rejects new jobs/workflows or known CI jobs repurposed
as unapproved deploy/probe alternatives. Negative fixtures cover job-condition
insertion/mutation, step-level disables, dispatch-shape widening and alternate
deployment jobs. It also preserves explicit public-hosted runner selection,
job-container service isolation, per-job grants and nonpersistent checkouts.

The active job retains GitHub environment `staging`. **A YAML environment
name alone does not create protection rules or scope repository-level secrets.**
The environment scoping stays in place, and secret placement is
environment-scoped with no repository-level fallback:

- The `staging` environment keeps its approved deployment approval and branch
  restrictions (only approved staging code, normally `main`).
- `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID` are stored only as
  Environment secrets, in `staging` and in `production`; there are no
  repository-scope copies, so only jobs running in those Environments can
  read them. The offline regression rejects any job that references the pair
  without declaring one of those Environments.
- The `staging` Environment must not hold the account-wide deploy token (#3051;
  the old secret is deleted from it once the release in flight at merge finishes).
  Staging jobs read `STAGING_CLOUDFLARE_API_TOKEN`, an account API token whose
  Worker permission is scoped per script (Individual Workers Editor) to
  `two-bot-next-staging`, `two-music-staging` and `two-music-followups-staging`,
  plus account-level Account Settings Read and Containers and Cloudchamber
  access for the staging rollout.
  Cloudflare answers 403 for any production Worker script, read or write.
  Residual risk: Containers and Cloudchamber permissions are account-wide, so
  this token can still list (and, by the same grant, change) the production
  container application, which receives `DATABASE_URL` and `DISCORD_TOKEN`.
  Cloudflare has no per-application scope for them; closing it needs a separate
  staging account and is tracked in its own issue. The
  `qualify` check that proves `two-music-production` was never uploaded uses
  `PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN`, an account token with Workers
  Metadata Read-Only and nothing else. `scripts/staging_token_boundary.py`
  is the live negative test (production Workers must answer 403, staging 200;
  it also reports the container read status as the residual; with the probe
  token set it also probes every other Worker the account lists); run it
  with the staging token after any re-scope. A new staging Worker script, including
  `two-bot-next-gradual-proof` for `gradual-promote-proof`, is not covered until
  the token's policy lists it, and a Worker's first workers.dev deploy needs the
  account subdomain read the token lacks. The offline regression
  rejects a staging job that reads `CLOUDFLARE_API_TOKEN` and any other job
  that reads either staging-only secret.
- As an in-file backstop behind the Environment branch policy, each
  `deploy-staging` Environment job (`schema-gate`, `roles-gate`, `deploy`)
  fails closed when its workflow ref is not `main`. The refusal is a step in
  the existing SHA check, not a job condition, so a wrong-ref run goes red
  instead of skipping silently.
- The existing deployment/approval principal can still deploy and the
  `STAGING_WORKER_URL` variable resolves in that environment.

## Staging schema-drift gate (automatic, plan-only)

Every `deploy-staging` run starts with the `soak-hold` job and then the
`schema-gate` job, and `deploy` needs the gates, so a staging database behind
the source fails the run before any deploy step instead of staying red
silently. The hold reads only the Operator-owned `STAGING_SOAK_HOLD_UNTIL`
repo variable. While armed, a run subject to the hold fails fast rather than
reporting success without deploying. Ordinary manual dispatches bypass this
hold; error-rate rollback rehearsal dispatches honor it. The schema gate job
runs only in the `staging-migrate-plan` environment with `contents: read`, builds the reviewed
`staging-migrate` binary at the exact deploy SHA, and runs
`scripts/ci/staging_schema_gate.py`, which invokes the binary's read-only
`--plan` through the plan environment's existing
`TWO_BOT_STAGING_PLAN_DATABASE_URL` binding (a login holding only
`two_bot_migrator_ro`). It never applies migrations, never reads the migrator
binding, and never creates or grants roles: non-empty `pending_before` exits
non-zero naming the pending versions and the manual `staging-migrate` apply
dispatch that fixes them, and the reviewed-apply fence is unchanged.

The expected staging identity is pinned independently of that secret: the
non-secret variables `TWO_BOT_STAGING_HOST`, `TWO_BOT_STAGING_DATABASE` and
`TWO_BOT_STAGING_BRANCH_ID`, scoped to the `staging-migrate-plan` environment
and Operator-owned. The gate (and then the binary's own `verify_target`)
refuses before any plan when the binding's host, database or PlanetScale
branch suffix does not match those pins, when a pin is empty, production-like
or a pooler endpoint, or when a PlanetScale pin carries no branch id; refusal
messages are fixed strings that echo neither the URL nor the pins. PlanetScale
hosts remain supported through the explicit branch pin — there is no blanket
host-suffix rejection. Until the three variables are set, the gate fails
closed on every deploy.

The plan manifest's `audit.connection_usage` (sessions summed from
`pg_stat_database.numbackends`, which the unprivileged plan login can read in
full, against `effective_max_connections`, or `max_connections` minus
`superuser_reserved_connections` when the effective field is absent) also
drives a warning, never a failure, when usage is strictly above 80% of that
non-superuser ceiling; older manifests without the effective/reserved fields
fall back to raw `max_connections` and label the ceiling as such.

## Staging rollback drill (manual)

`staging-rollback-drill.yml` offers an [on-demand automatic proof](production-deploy.md#on-demand-staging-proof)
and a [Worker-version rollback](runbook.md#worker-version-rollback). The proof dispatcher has no Cloudflare
or ownership credentials. A separate job alerts on failure with `GITHUB_TOKEN` (`issues: write`).

For the manual Worker-only option, pass a named, previously served
`target_version` (never "latest"). It is an optional string with empty default:
empty selects the automatic proof, not an inferred Worker target. The `drill`
job runs only on a manual dispatch from `main` with a non-empty target, in the
`staging` environment, and holds the `deploy-staging` job-level concurrency
lane without cancelling. Pinned checkout, pinned setup-node and the script run
are unconditional within that job; a fourth `always()` step uploads evidence.
The input travels through the environment to `scripts/staging_rollback_drill.py`.
The four existing staging bindings (`STAGING_WORKER_URL`,
`STAGING_OWNERSHIP_CONTROL_TOKEN`, `CLOUDFLARE_API_TOKEN`,
`CLOUDFLARE_ACCOUNT_ID`) are scoped to the script step alone. It creates,
rotates and exports no credential and has no production path.

The script fences the singleton, moves the Worker to the target with one
Cloudflare deployment request, hands ownership to it, times the first `/readyz`
200 against the 60 s budget, then restores the original version the same way.
The deployment request never sends `force`, so a target whose secrets changed
since it was deployed is refused; Wrangler's non-interactive rollback would
answer yes to that prompt. The request sets `code_update_strategy` to
`immediate` because Wrangler 4.152's default is `deferred` with a 300 s maximum
delay, which would keep the old Durable Object code serving for up to five
minutes. A 401/403 stops the run and skips the restore; it never retries with
another credential. Recovery then is a `deploy-staging` dispatch with
`release_fence=true` once the binding is fixed. Only allowlisted ids, integers,
statuses and timestamps reach the log, the job summary and the evidence file.

## Staging events read (manual)

`staging-events-read.yml` is a manual, staging-only, read-only workflow that
gives the B2 soak its processed-side evidence ([evidence-route.md](evidence-route.md)
step 2) without handing any agent a database credential. The regression pins it
as `workflow_dispatch`-only with exactly two required string inputs
(`window_start`, `window_end`; no member, guild or default). Its single `read`
job runs only from `main`, in the `staging-events-read` environment, on the
`ubuntu-latest` runner for job `read`, with `contents: read`, a 5-minute timeout and its
own non-cancelling concurrency group. It has exactly three unconditional steps:
pinned checkout without persisted credentials, one Run step that passes the
inputs through the environment (never an inline expression) to
`scripts/staging_events_read.py`, and the 14-day upload of
`staging-events-read-<run_id>.json`. Its three secrets are
`TWO_BOT_STAGING_EVENTS_RO_DATABASE_URL` (role `two_bot_events_ro`, column-limited
`SELECT` on `events`), `STAGING_EVENTS_READ_EXPECTED_HOST` (independently pinned
staging endpoint hostname), and `STAGING_FIXTURE_MEMBER_ID`, scoped to that Run
step. The host and member are secrets rather than variables because a step's
`env` block prints variable values on the public run page. No `set -x`, no
wrangler, no production path.

The script refuses before connecting unless the window is a past UTC window of
at most 15 minutes, the guild is the pinned TWO Staging guild (the live guild
refuses), the login names role `two_bot_events_ro` on database `two_bot`, and
the URL host exactly matches the independent staging-host pin. It forces
libpq `sslmode=verify-full` with the runner's system CA bundle, so the server
certificate must authenticate that host. It keeps the password out of the
process list, runs every statement in a `READ ONLY` transaction, never echoes
the client's error text, and writes only an ordinal, `event_type` and
`recorded_at` per row.

## Staging privacy verify read (manual)

`staging-privacy-verify-read.yml` is a manual, staging-only, read-only
workflow that gives the privacy fixture its purge-verification counts
([privacy.md](privacy.md) staging section) without handing any agent a
database credential. The regression pins it as `workflow_dispatch`-only
with exactly one required choice input (`guild`: `g` or `h`, no member,
window or default). Its single `read` job runs only from `main`, in the
`staging-privacy-verify-read` environment, on the `ubuntu-latest` runner for job
`read`, with `contents: read`, a 5-minute timeout and its own
non-cancelling concurrency group. It has exactly three unconditional steps:
pinned checkout without persisted credentials, one Run step that passes the
input through the environment (never an inline expression) to
`scripts/staging_privacy_verify_read.py`, and the 14-day upload of
`staging-privacy-verify-read-<run_id>.json`. Its four secrets are
`TWO_BOT_STAGING_PRIVACY_RO_DATABASE_URL` (role
`two_bot_privacy_verify_ro`, column-limited `SELECT` on exactly six
tables), `STAGING_PRIVACY_VERIFY_EXPECTED_HOST` (independently pinned
staging endpoint hostname), `STAGING_FIXTURE_MEMBER_ID`, and
`STAGING_PRIVACY_VERIFY_H_GUILD_ID` (second-guild pin, unset until
recorded and verified not-live), scoped to that Run step. The pins and
member are secrets rather than variables because a step's `env` block
prints variable values on the public run page. No `set -x`, no wrangler,
no production path.

The script refuses before connecting unless the guild alias is `g` or `h`
(`h` refuses until its pin is bound, well-formed, distinct from staging and
not the live guild), the login names role `two_bot_privacy_verify_ro` on
database `two_bot`, and the URL host exactly matches the independent
staging-host pin. It forces libpq `sslmode=verify-full` with the runner's
system CA bundle, so the server certificate must authenticate that host. It
keeps the password out of the process list, runs every statement in a
`READ ONLY` transaction, never echoes the client's error text, and writes
only the guild alias, all-time pair counts, sweep counts, receipt actors
and timestamps. The 15-minute events-smoke window does not apply; counts
above one million fail closed.

## Staging retention census (manual)

`staging-retention-census.yml` is a manual, staging-only, read-only workflow
that reports the event-store retention-expiry evidence (migration ledger and
expiry-index presence, eligible-old vs fresh counts by retention family, and
a bounded stable-cohort digest before and after one natural ~900 s DryRun
interval) without handing any agent a database credential. The regression
pins it as `workflow_dispatch`-only with no inputs. Its single `census` job
runs only from `main`, in the existing no-reviewer `staging-migrate-plan`
environment, on the `ubuntu-latest` runner for job `census`, with `contents: read`, a
30-minute timeout covering the script's single in-job sleep, and its own
non-cancelling concurrency group. It has exactly two unconditional steps:
pinned checkout without persisted credentials, and one bash Run step that
calls `scripts/staging_retention_census.py` with the plan secret plus the
three non-secret staging pins via the environment only. There is no artifact
upload: counts, digests and timestamps never leave the run log and summary.
No `set -x`, no wrangler, no apply route, no production path.

The script refuses before connecting unless the login is a bare staging
login on the pinned staging database at the pinned staging host (pooler
endpoints and production-like names refuse; a PlanetScale host requires a
matching branch pin). The login is a separate identity holding only
`two_bot_migrator_ro` (that group is `NOLOGIN`), mirroring the plan binary:
every connection runs `SET ROLE two_bot_migrator_ro` before its `READ ONLY`
transaction, the server must then report that role and database, and a
login holding `two_bot_migrator` refuses. It forces libpq
`sslmode=verify-full` with the runner's system CA bundle, keeps the
password out of the process list, runs every statement in a `READ ONLY`
transaction with statement and lock timeouts, runs no DDL (no `CREATE
EXTENSION`: a missing pgcrypto yields count/min/max without a digest),
never echoes the client's error text, and never invokes retention or
activates Execute. The ledger scope is exactly the two expiry migrations
(444/445); both cohort captures reuse one server-anchored window, so the
bounds cannot move between them. An empty cohort or empty family is a
reported limitation, never a pass.

### Agent observation contract

The default text report and optional `--json` output project the same admitted
result. JSON is exactly one document (no progress prose): `schema_version: 1`,
`status`, `observations`, `limitations`, `error`. Each observation has a stable
`id`, `code`, typed `value` and `next_action`; limitations omit `value`. IDs are
`observed_before`, `observed_after`, `migrations`, `indexes`, `counts`,
`cohort_before`, `cohort_after`, optional `digest_match`, `mode` and `counters`.
Codes are `observed` or `unobserved`; mode/counters always have null values.
Limitation IDs/codes are `empty_cohort`, `pgcrypto_absent` and `empty_families`.
Empty cohorts and absent pgcrypto suppress `digest_match`; a mismatch is observed
data, not a read failure. None of these observations proves retention execution.

Database timestamps accept ISO dates with space/T, up to six fractional digits,
and explicit Z or signed HH, HHMM, HH:MM or HH:MM:SS zones (hours 00–15,
minutes/seconds 00–59). Calendar-invalid, infinite, unzoned or suffixed values
fail closed. Output is UTC `YYYY-MM-DD HH:MM:SS[.ffffff]+00`; bounds are compared
as instants and every cohort count must be 0–1000, in both digest variants.
Capture clocks retain millisecond RFC3339. SQL and the frozen window are unchanged.

`observed` exits 0, including limitations. `refused` exits 2; `read_failed` and
`publication_failed` exit 1. Failed JSON documents contain no observations and
an error with only `code`, boolean `retryable` and fixed `next_action`. Text-mode
failures prefix the structured line with the fixed refusal or read cause. Summary
write failures are protected too: no raw OS/exception text, traceback or success
marker. On success `GITHUB_STEP_SUMMARY` receives the same text projection even
in JSON mode; read/refusal failures do not append a partial census.

Verify offline, without database/network access or a real interval sleep:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/ci -p 'test_staging_retention_census.py' -v
```

## Staging fixture census (manual)

`staging-fixture-census.yml` is the point-in-time companion: it runs the
same script in `fixture-scope` mode over the seven fixture tables the
read-only role can `SELECT` (per-table totals plus fixture-marker
counts with the two pinned auxiliaries, and the anonymous per-table
guild inventory). The regression pins the same shape as the retention
census: `workflow_dispatch`-only with no inputs, one `fixture-census`
job from `main` only, the existing no-reviewer `staging-migrate-plan`
environment, the `ubuntu-latest` runner for job `fixture-census`,
`contents: read`, exactly two unconditional steps, log only with no
artifact, and no `set -x`, wrangler, apply, seed or purge route. The
only deliberate differences are its own non-cancelling concurrency
group, a 10-minute timeout (no in-job sleep), a sparse checkout of
`scripts/staging_retention_census.py` at the dispatch commit, and the exact
`fixture-scope` command. Both fixture query groups share one psql session and one
`REPEATABLE READ, READ ONLY` transaction, so the evidence has a single
database snapshot despite concurrent staging writes. The report timestamp
records runner-clock capture completion. The identity, role, timeout and
output fences are the shared ones above; the marker prefix is fixed in
the queries, so no per-run value ever crosses the dispatch boundary.
Do not dispatch until the security review for the fixture queries is
recorded. Procedure: `docs/staging-fixture-census.md`.

## Production route

`deploy-production.yml` (main #243) is the one live deployment workflow. The
regression pins it to `workflow_dispatch`, a completed `deploy-staging` run on
`main`, and the daily schedule backstop — never push or PR. Its `production`
job must need `guard`, `soak`, `recheck`, `schema-gate` and `roles-gate`, run in GitHub environment `production`
and carry exactly the pinned condition (not cancelled, guard success, no skip, a completed soak, a fresh recheck pass — or a
skipped recheck on manual runs only — and both gates green unless a
rollback or live-SHA redeploy waives them); any other condition fails the regression. The `recheck`
job must need `guard`, `soak`, `schema-gate` and `roles-gate` so its fresh hold/live/dispatch read happens after the last long build,
and must skip while an operator dispatch is active. Deploy and ownership status share the
bounded `deploy-production` queue. The guard, gates, soak and recheck
carry none, so a sleeping promotion can never delay a rollback behind it.
The `guard` job may not have an environment, call a reusable workflow, or contain
deploy/probe steps. Its script must still require a deploy-staging run with
`status="success"` on the SHA, plus required reviewers on the production
Environment. Negative fixtures cover extra triggers, removed `needs` or
environment, a bypass condition, deploy steps in the guard, and dropping those
checks.

A merge is not evidence of staging deployment or qualification. Consult
`deploy-staging.yml` at the relevant ref for its triggers and verify completed
qualifying evidence for the intended exact `main` SHA. A skipped, failed or
missing run does not qualify that SHA. If evidence is absent, keep promotion
held and follow the separately authorized [qualification/recovery procedure](staging-rollout-gate.md#full-window-workflow-and-recovery-semantics).
This does not authorize a production bypass. A pinned drill dispatch (a `sha`
below the workflow head)
deploys the pin but fails its run red in the `pinned-history-guard` job after
the synthetic, so it never mints a successful run the guard could mistake for
staging history of the head.

Same-repo reusable calls (`staging-soak.yml`, `voice-synthetic.yml`) use a
`./.github/workflows/` path at the caller's commit, and each caller grants only
what the called workflow needs. Under a default-deny top level, a called
workflow can only narrow the caller's grant.

Environment settings, secrets, branch protection, and deployments are not
modified by this code change. An inaccessible environment API response is not
proof of protection or proof of absence. Never create/substitute credentials to
resolve such a response.

## Source snowflakes

`ci.yml` does not run these; run them by hand when touching the gate.

```sh
python3 scripts/ci/check-src-snowflakes.py
python3 scripts/ci/verify-codeowners.py
```

The snowflake gate scans `crates/*/src/**/*.rs` alongside `src/**/*.rs` for decimal literals/strings with
17–20 digits, including numeric separators and raw strings. Comments and exact
`#[cfg(test)]` inline modules are excluded. External test modules must start with
an explicit `#![cfg(test)]`; filenames alone do not exempt source. Integration-test
fixtures under `crates/*/tests` are not production source. A production item after a test module
is still scanned. This is a lexical guard, not a Rust constant-expression
interpreter: computed, encoded, and non-decimal values still need code review.

`scripts/ci/snowflakes-allowlist.json` pins **31 existing occurrences**, each by
path, value, and full source line with a reason. This is a compatibility baseline,
not a claim that existing source is ID-free:

- 24 frozen onboarding catalog/parity constants and destinations already shipped
  on main. Replacing these would change public constants and role/channel
  routing; runtime wiring receives per-guild configured IDs.
- Five backup preflight identity/guild pins, which reject incorrect bot identity
  and unsafe live-guild operations. Removing safety pins is not a lint fix.
- Two cutover constants: the live-guild refusal sentinel and the legacy staging
  soak fixture.

There are no file-wide or value-wide exceptions. A new use, duplicate, changed
value/line, or stale allowance fails the gate. Any baseline reduction or expansion
requires a justified reviewed change; never encode/move literals merely to hide
from the gate. Existing compatibility data should be removed only with a
separately verified runtime/config migration.

## Console macros and ownership

All six Cargo packages inherit workspace Clippy `print_stdout = "deny"` and
`dbg_macro = "deny"`. Only the nine cutover operator binary modules and the bot
backup/database-role CLI modules, the preflight report/help functions, and the
local metrics measurement example allow stdout for intentional human/JSON/SQL output. Debug
macros remain denied even in CLI code. Runtime/library code uses tracing.
Regression fixtures verify every package inherits the lint policy and the
stdout exception paths remain CLI-only. CI Clippy provides compilation-based
enforcement; those offline configuration fixtures are not a replacement for it.

CODEOWNERS verification requires a non-empty repository-wide `*` rule, validates
owner syntax, rejects unsupported patterns, and rejects later ownership-erasing
rules. It verifies offline coverage, not GitHub account/team write access or
branch protection. The existing advisory ownership policy is unchanged.

## Static audit exceptions

`deploy-production.yml` carries two inline suppressions for its automatic
promotion trigger. `dangerous-triggers` on the `workflow_run` notifier: the
trigger only wakes the run, and the guard re-resolves the SHA from the API
and refuses unless it is on `origin/main` with green `Check`, `worker
check` and a successful `deploy-staging` run, inside the protected
`production` Environment. `github-env` on the deploy-config render step:
the only value written is a fixed `$RUNNER_TEMP` path, with no trigger,
input or API data reaching `GITHUB_ENV`.

The former `if: ${{ false }}` staging suspension (and its narrow
`obfuscation` suppression) is removed by this re-activation; the workflow
carries no such suppression. The offline regression now requires the deploy
job to carry no job condition at all.

Pedantic zizmor may report informational `superfluous-actions` advisories for
remaining pinned Rust toolchain Actions. Their Action SHAs and pin comments
are preserved until those callers migrate.

## Public-hosted runner contract

Every `ci.yml` job runs on `ubuntu-latest` unless the repository variable
`CI_HEAVY_RUNNER` is `boat` and the run is a first attempt on protected `main`
or a same-repository PR into `main`, started by `Rick7C2`,
`togetherweown[bot]` or `two-ops-two-bot-next[bot]` (both the original and the
triggering actor). Reruns, forks, other refs and other actors fall back to
`ubuntu-latest`. The `lint` job's runner expression in
[`ci.yml`](../.github/workflows/ci.yml) is the source of truth. A runner limit
can delay or refuse a job even when the route is allowed.

## Native Rust setup

Rust setup in `ci.yml` executes `.github/scripts/install-rust-toolchain.sh` with an exact
`RUST_TOOLCHAIN` and explicit `RUST_COMPONENTS`, matching `rust-toolchain.toml`. Native setup
installs the minimal profile without self-update, selects the same default, and
verifies the explicit toolchain. Existing fail-closed retry steps and their
conditions remain. No migrated lane requested extra targets or a directory
override, or consumed the former action's outputs. The Cargo incremental/color
defaults are preserved.

Hosted Ubuntu and the pinned Rust job containers must supply `rustup`, `cargo`
and `rustc` on PATH. Missing tools fail explicitly; setup never runs a downloaded
bootstrap or silently uses the image's moving default. Offline shim tests prove
argument boundaries and failures, not hosted tool availability or compilation.
