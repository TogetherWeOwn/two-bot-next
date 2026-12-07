# CI security gates

`ci.yml` has one required check, `Check`, an aggregate over every other job.
`Lint` runs rustfmt, clippy, rustdoc, cargo-deny and the `Secret<T>` Debug guard
(`scripts/check-secret-debug.py`). `ci.yml` grants `contents: read` at workflow
scope and every checkout in it sets `persist-credentials: false`; the deploy
workflows default to `permissions: {}` and declare job-specific grants. Other
workflows (for example `pr-limits.yml`) carry their own permissions and checkout
settings. Untrusted PR metadata travels through environment variables, never interpolated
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

There is no standing "deploy every merge to staging" workflow. Staging is the
shared Worker that preview deploys use: `deploy-preview.yml` deploys a
same-repository PR's head to it when the PR carries the `preview` label (every
push to the PR while labeled redeploys it), and `deploy-preview-cleanup.yml`
redeploys `main` to it when the label is removed or the PR closes (skipped
while another open PR still holds the label). One preview serves at a time
(concurrency group `two-bot-preview`). See [production-deploy.md](production-deploy.md#previews-replace-staging).

`CLOUDFLARE_ACCOUNT_ID` is a shared secret across the `staging` and
`production` Environments with no repository-scope copy. Staging jobs read
`STAGING_CLOUDFLARE_API_TOKEN` and `STAGING_OWNERSHIP_CONTROL_TOKEN`, scoped
to Worker scripts `two-bot-next-staging`, `two-music-staging` and
`two-music-followups-staging` (Individual Workers Editor) plus account-level
Containers/Cloudchamber access for the rollout; Cloudflare answers 403 for any
production Worker script read or write. `scripts/staging_token_boundary.py`
is the live negative test (production Workers must answer 403, staging 200);
run it after any re-scope.

Previews run the PR's own code with the `staging` Environment's secrets, so
that Environment allows `main` and `refs/pull/*/merge`. Anyone who can push a
branch can therefore use `STAGING_CLOUDFLARE_API_TOKEN` and the other staging
secrets, and the Containers/Cloudchamber grant is account-wide: this token can
still list (and, by the same grant, change) the production container
application, which receives `DATABASE_URL` and `DISCORD_TOKEN`. Keep push
access to trusted people and agents only; the label gates the deploy, not the
code.

There is no staging schema-drift gate or staging rollback drill workflow
anymore. `staging-migrate.yml` still plans/applies staging migrations
on its own dispatch (unchanged); nothing gates a Worker deploy to staging on
that plan, since staging deploys now come from `deploy-preview.yml` and
`deploy-preview-cleanup.yml`, not a dedicated staging CI pipeline.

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

`deploy-production.yml` is the one live deployment workflow, and every merge
to `main` runs it (`push` on `main`, plus `workflow_dispatch` to redeploy
`main`) — there is no staging-run gate, no reviewer and no SHA input. Its
`deploy` job runs in GitHub environment `production`, needs `changes` and
`migrate_apply` (or its skip), and is scoped to this repository on
`refs/heads/main`. `migrate_plan`/`migrate_apply` run in the
`production-migrate-plan`/`production-migrate-apply` environments with no
approval step. See [production-deploy.md](production-deploy.md) for the full
job breakdown and the automatic rollback on a failed readiness check.

Same-repo reusable calls (`staging-soak.yml`, `voice-synthetic.yml`) use a
`./.github/workflows/` path at the caller's commit, and each caller grants only
what the called workflow needs. Under a default-deny top level, a called
workflow can only narrow the caller's grant.

Environment settings, secrets, branch protection, and deployments are not
modified by this code change. An inaccessible environment API response is not
proof of protection or proof of absence. Never create/substitute credentials to
resolve such a response.

## Console macros

All six Cargo packages inherit workspace Clippy `print_stdout = "deny"` and
`dbg_macro = "deny"`. Only the nine cutover operator binary modules and the bot
backup/database-role CLI modules, the preflight report/help functions, and the
local metrics measurement example allow stdout for intentional human/JSON/SQL output. Debug
macros remain denied even in CLI code. Runtime/library code uses tracing.
Regression fixtures verify every package inherits the lint policy and the
stdout exception paths remain CLI-only. CI Clippy provides compilation-based
enforcement; those offline configuration fixtures are not a replacement for it.

## Static audit exceptions

`deploy-production.yml` triggers only on `push` to `main` and
`workflow_dispatch` — no `workflow_run` trigger, so there is no
`dangerous-triggers` suppression to carry. It has two `github-env`
suppressions in the `deploy` job: the deploy-ID computation step (the script
prints only a shape-enforced `DEPLOY_ID=<id>` line) and the config-render
step (writes only a fixed `$RUNNER_TEMP` path), neither fed by trigger,
input or API data.

Pedantic zizmor may report informational `superfluous-actions` advisories for
remaining pinned Rust toolchain Actions. Their Action SHAs and pin comments
are preserved until those callers migrate.

## Public-hosted runner contract

Every `ci.yml` job runs on `ubuntu-latest` unless the repository variable
`CI_HEAVY_RUNNER` is `boat` and the run is a first attempt on protected `main`
or a same-repository PR into `main`, started by `Rick7C2`,
`togetherweown[bot]` or `two-ops-two-bot-next[bot]` (both the original and the
triggering actor). Reruns, forks, other refs and other actors fall back to
`ubuntu-latest`. The `worker` job also has a fallback: a same-repository PR
(including reruns and any actor) uses `blacksmith-2vcpu-ubuntu-2404` when
`CI_BLACKSMITH_2VCPU` has that value. The `lint` and `worker` runner
expressions in [`ci.yml`](../.github/workflows/ci.yml) are the source of truth.
A runner limit can delay or refuse a job even when the route is allowed.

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
