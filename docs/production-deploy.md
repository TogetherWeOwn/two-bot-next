# Production Worker deploy

Every merge to `main` deploys production automatically. There is no staging
soak, no required reviewer, and no SHA input: `.github/workflows/deploy-production.yml`
runs on `push` to `main` and on `workflow_dispatch` (which redeploys `main`
from whichever branch it is run on — only run it from `main`). It follows
t3code's `deploy-relay.yml` shape. The cutover gates in [cutover.md](cutover.md)
still apply to the cutover itself; this doc covers ordinary releases.

Concurrency group `two-bot-production` never cancels an in-flight run
(`cancel-in-progress: false`), but GitHub replaces an older **pending** run in
the group with a newer one, so the latest push to `main` always ends up live
even if several merges land close together.

## How a deploy works

`deploy-production.yml` has four jobs:

1. **`changes`** — compares `crates/cutover/migrations`, `crates/store/migrations`
   and `migrations.lock` between the current live revision (read from
   production `/readyz` via `scripts/digest_resolve.py`) and the pushed SHA.
   If neither changed, migration planning is skipped.
2. **`migrate_plan`** (environment `production-migrate-plan`) — builds the
   `staging-migrate` binary at the pushed SHA and runs it `--target production
   --plan`: a read-only report of migrations pending on both the cutover and
   store chains. Only runs when `changes` found a migration diff.
3. **`migrate_apply`** (environment `production-migrate-apply`) — runs
   `staging-migrate --target production --apply` with exactly the pending
   versions the plan reported and the plan's manifest hash. No approval step;
   it applies whatever the same run's plan already showed as pending.
4. **`deploy`** (environment `production`, 15-minute timeout) — renders the
   Wrangler config with `scripts/production_deploy.py render`, runs
   `wrangler deploy --env production`, takes over the gateway with
   `wrangler/scripts/production-ownership-control.mjs`, then checks `/health`
   and `/readyz` on the new build (see below). It posts the `deploy /
   production` commit status and records a GitHub Deployment.

`deploy` needs `changes` and `migrate_apply` (or its skip) to succeed; a
migration plan/apply failure blocks the deploy.

## Environments, secrets and vars

| Environment | Secrets | Vars |
| --- | --- | --- |
| `production` | `CLOUDFLARE_ACCOUNT_ID`, `CLOUDFLARE_API_TOKEN`, `PRODUCTION_OWNERSHIP_CONTROL_TOKEN` | repo vars `PRODUCTION_WORKER_URL`, `STAGING_WORKER_URL` (deploy refuses if either is unset, not `https://`, or equal); `TWO_MUSIC_LYRICS_ENABLED` (optional, defaults off) |
| `production-migrate-plan` | `TWO_BOT_PRODUCTION_PLAN_DATABASE_URL` (read-only `two_bot_migrator_ro`) | `TWO_BOT_PRODUCTION_HOST`, `TWO_BOT_PRODUCTION_DATABASE`, `TWO_BOT_PRODUCTION_BRANCH_ID` |
| `production-migrate-apply` | `TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL` (`two_bot_migrator`) | — |

The `production` Environment's only protection is a main-only deployment
branch policy — no required reviewers. `production-migrate-apply` has no
approval step either; the apply job trusts the plan it just ran in the same
workflow run.

## Build identity and the `/readyz` gate

The deploy computes a deploy ID (`YYYY.MM.DD.N+sha7`) and passes it and the
run's `build_id` (`<run id>-<run attempt>`) to Wrangler as `image_vars`, which
land in `/readyz` as `build_revision`, `build_id` and `deploy_id`. After
ownership takeover, the gate polls `/health` and `/readyz` every 10 seconds:
first a passing answer (gateway `ready`, revision/build/deploy IDs matching
this run) within ~5 minutes, then a run of 6 consecutive passing polls
(~1 minute stable) within a further ~5 minutes. `scripts/production_deploy.py
readyz` grades each answer; a malformed, oversized or mismatched body fails
the poll without echoing the remote value.

## Watching a deploy

- Actions tab: the `Deploy production` workflow run for the merge commit.
- The `deploy / production` commit status on the commit.
- The run summary records the SHA and old/new Worker version IDs.
- `/health` and `/readyz` on `PRODUCTION_WORKER_URL` directly.

## Recovery

**Automatic rollback.** If the `/health`/`/readyz` gate fails after a
successful deploy and ownership takeover, `scripts/worker_container_rollback.py`
restores the pre-deploy Worker version and container image it snapshotted
before `deploy` ran, and re-verifies readiness on the restored build. The run
still ends failed — the rollback restores service, it never certifies the
failed build. No dispatch, input or reviewer is needed for this; the `rollback`
job runs after `deploy` fails, times out or is cancelled, and does nothing when
production still serves the pre-deploy version. If the rollback job itself
fails, re-run it (it reads the snapshot its deploy attempt uploaded).

**Recording failures.** Writing the Deployment record and the `deploy / production`
commit status happens after the gate decided. GitHub 5xx answers are retried, and
a record that still fails warns instead of failing the job, so a GitHub outage
never rolls back a healthy deploy.

**Fix forward / redeploy.** There is no SHA or rollback input. To undo a bad
change, merge a revert PR; it deploys automatically like any other merge. To
redeploy the current `main` (for example after a transient Cloudflare error),
run `workflow_dispatch` on `deploy-production.yml` from `main`.

## TWO Music

The Music Worker and its container deploy separately from the bot, through
`deploy-music-production.yml` (actions: `release`, `staging`, `production`,
`drain`, `catalogue-*`). A merge to `main` that changes a Music input reaches
Music production by itself: when CI finishes green on the push,
`deploy-music-auto.yml` dispatches `release` for that SHA. `release` uploads
staging and then production in one run, which holds the workflow's queue
throughout, so no other staging upload can replace the build it promotes.
It refuses a commit older than production's, and any commit after a drain.
Use `release` for a hand deploy too; separate `staging` and `production`
dispatches (needed to go back or to resume after a drain) can be split by
another run, and `production` then refuses. A hand rollback to an older commit
lasts only until the next merge, which releases `main` again: to stay back,
merge a revert, or disable `deploy-music-auto.yml` first. The inputs are `RELEASE_INPUTS` in `wrangler/scripts/music-deploy.py`.
A commit is skipped when production already serves it or a newer one, when no
input changed since production's last release, and after an operator `drain`
(a hand `production` dispatch resumes). Music has no `/readyz`: a release is
proven when Cloudflare serves that run's upload, tagged with the SHA, at 100%
with the committed pool (`music-deploy.py live`). Disable the workflow to stop
automatic releases.

A release replaces the container, which interrupts any song playing. The player
saves its session to the Worker, and the Worker restores it in the same voice
channel when someone is still listening, without a member command; the log line
is `music_session_restored`, with the milliseconds since the old player was
released. A drain (pool 0) discards saves instead. A release whose old image
cannot save (the first one with this feature, or the one after a rollback past
it) loses the queue, so members run `/play` again. Prefer a quiet moment for a
hand release; the auto path does not wait for one.

To revert the resume feature, revert the player change first, let that release
finish and wait 3 minutes, then revert the Worker change. The Worker code is what
deletes saves, which hold requester IDs, so reverting it first can strand them. A
hand dispatch of a commit older than the Worker change rolls both back at once
and leaves saves stored until a release with it returns, so keep that short.

## Migration rules

Migrations must be expand/contract and rollback-safe: the previous release
must still run against the new schema. `scripts/check_migration_rollback_safe.py`
runs in the `Check` workflow on every PR and fails a PR whose migration drops
or renames a column or table, or adds a `NOT NULL` column with no `DEFAULT`.
Ship a contract (drop) migration only in a later release, after no code path
still reads the dropped column.

Role grants for new tables (`sql/database_role_matrix.sql`) are not part of
this pipeline — an operator still applies them by hand. A deploy whose new
code needs a grant that was never applied fails its readiness check and rolls
back the same way as any other failed deploy.

## Previews replace staging

Labeling a same-repository PR `preview` runs `deploy-preview.yml`: it deploys
the PR head to the shared `staging` Worker, takes ownership, and opens a
120-minute use window. Every push to the PR while the label is on redeploys
it. Deploys run one at a time (concurrency group `two-bot-preview`), but staging is
one Worker, one container and one test guild: the newest deploy replaces
whatever preview was there, so keep the `preview` label on one PR at a time.

Removing the label or closing the PR runs `deploy-preview-cleanup.yml`, which
redeploys `main` to staging — skipped while another open PR still carries the
`preview` label, so staging is not pulled out from under it. It then takes
staging over for `main` and ends the preview's use window, so staging idles
until the next preview. Dispatching the workflow does the same whenever no
labeled PR is open.

The `staging` Environment's branch policy must allow `main` and
`refs/pull/*/merge` for previews to run; the music deploy guard accepts exactly
that pair. The preview job runs the PR's own code with staging secrets, so see
[ci-security.md](ci-security.md#staging-deployment) for what that exposes.

Staging database migrations for a preview still go through `staging-migrate.yml`
(unchanged); the preview workflow itself only deploys the Worker and
container.

`release.yml` (nightly/stable) only tags what is actually live: there is no
"staging deploy succeeded" gate, and stable tagging still requires production
to serve the release commit.

## 48-hour watch log (TOG-9699)

The cutover executor records each checkpoint with
`scripts/cutover_watch_checkpoint.py` — one checkpoint per call — and pastes
the emitted row onto the execution card at `T_0` (first `/readyz` 200 on the
production revision) until evidence-complete closure or the maximum initial
watch deadline `T_0 + 48 h`. The 48h bound is not mandatory idle calendar or
automatic acceptance. Apply [cutover.md §48-hour watch](cutover.md#48-hour-watch):
all approved checklist/feature/voice/production receipts, prescribed actual timer/
workload coverage, independent B2, no unexplained loss/resource/recovery gaps,
singleton/data/job writer fences, migration/watermark/permission/rollback proof
and a warm reverse-reconciliation manifest are required. B2 is **NOT VERIFIED**,
`T` **unset**, B4 **NO-GO** until those independent gates pass. This documentation
does not supply numeric B2 resource criteria, a live producer/fixture executor
or a long-use grant. Normal monitoring and warm Coolify/recovery points remain
after closure; no retirement authority is implied.

At `T_0+48h`, missing evidence stays **INCOMPLETE**: cutover lead, Release Manager
and data lead decide hold/incident/rollback, with accountable owner, deadline
and next action. No silent extension or pass by timeout.

Checkpoint example (a point readiness observation, not B4 acceptance):

```sh
python3 scripts/cutover_watch_checkpoint.py --checkpoint +15m \
    --expected-sha <40-hex> --expected-build-id <run-id>-<attempt> \
    --production-url https://<production-worker>/ \
    --format markdown
```

`--checkpoint` is one of the five labels `+15m`, `+1h`, `+6h`, `+24h`,
`+48h`, matching the five checkpoint rows below while the watch remains open; `--expected-sha` is the
deployed commit from the watch header and `--expected-build-id` is that
deploy run's `<run id>-<attempt>` from the run summary. The script is
read-only: one GET to `/readyz`, no writes, migrates, or DB connections. It
emits GO only on a 200 with every component ready and an exact
revision/build-ID match; anything short of a full match is EXTEND, never
GO. A point GO is not B4 sign-off or proof of timer/workload coverage; a
ROLLBACK decision retains its separate authority. Checkpoints follow
[cutover.md](cutover.md) §48-hour watch. Poll read-only on a short cadence
(suggested 60 s); record findings, not every healthy poll.

`--format json` emits the same checkpoint as a one-line machine receipt
instead of the table row, with stable `reason` ids and a `next_action`:

```json
{"checkpoint": "+15m", "verdict": "GO", "reason": "ready_match", "reason_detail": "/readyz 200: all 4 components ready, revision matches the SHA, build 700-1", "origin": "https://two-bot-next-production.<sub>.workers.dev", "expected": {"build_revision": "<40-hex>", "build_id": "<run>-<attempt>"}, "observed": {"build_revision": "<40-hex>", "build_id": "<run>-<attempt>"}, "next_action": "paste the GO row onto the execution card and continue the watch"}
```

### Watch header (record once at T_0)

| Field | Value |
|---|---|
| `T_0` (UTC, ISO-8601) | |
| Deployed commit SHA | |
| New Worker version ID (rollback `sha` if re-dispatching) | |
| Previous Worker version ID (**the rollback command's `<version-id>`**) | |
| Watch deadline (`T_0 + 48 h`) | |
| Named coverage | |

The previous version ID comes from the dispatch run's summary, which records
the SHA and the old and new Worker version IDs. Keep it in this header for the
whole watch so the rollback dispatch never has to hunt for it.

### Watch rows (one per finding and per checkpoint)

| UTC timestamp | `T_0` offset | Signal | Observation | Disposition |
|---|---|---|---|---|
| | +15 min checkpoint | `readyz` / `revision` | `/readyz` status + compiled revision/build-ID match | |
| | +1 h checkpoint | `readyz` / `revision` | | |
| | +6 h checkpoint | `readyz` / `revision` | | |
| | +24 h checkpoint | `readyz` / `revision` | | |
| | +48 h checkpoint | `readyz` / `revision` + sign-off | | |
| | | `gateway` | IDENTIFY / RESUME / READY / RESUMED / invalid session / close code + session-start budget | |
| | | `help` | Approved branding readbacks and deletions | |
| | | `naming` | Approved same-room empty and occupied-again transitions | |
| | | `error-class` | one fixed class below, no raw text | |
| | | `rollback-decision` | GO / EXTEND / ROLLBACK + version-ID record | |

Use the [optional offline T0 report](t0-acceptance-smoke-contract.md#production-execution-card-handoff)
to summarize these Help and naming rows with the saved passive gateway summary.

- `readyz`: HTTP status and the four always-present components (`process`, `gateway`,
  `database`, `token_invalid`) (`crates/bot/src/server.rs:228-240`, `:177`, `:191-209`;
  re-checked at `bce86a791`); 200 needs every component `ready`. Only a
  `gateway` at `down` or `starting` is parked; a `database` or `token_invalid`
  at `down` is a fault. 503 parked is truthful, never acceptance; sustained
  503 past the measured recovery budget is a rollback trigger.
- `revision`: the exact compiled revision/build ID baked into the Rust
  `/readyz` response (mirrors the `GITHUB_SHA` /
  `GITHUB_RUN_ID-GITHUB_RUN_ATTEMPT` provenance in
  [Build identity](#build-identity-and-the-readyz-gate)). Any mismatch with the
  deployed SHA fails the checkpoint.
- `gateway`: record each reconnect, invalid session (`d: false` clears durable
  state; close codes 4007/4009 force a fresh IDENTIFY) and the current
  session-start budget, per the gateway signals in [cutover.md](cutover.md)
  §48-hour watch. No restart loop may consume the recovery reserve.
- `error-class`: fixed vocabulary only, from
  [startup-diagnostics.md](startup-diagnostics.md) —
  `listener_bind_failed`, `gateway_override_invalid`,
  `database_connect_failed`, `store_unavailable`,
  `gateway_pool_connect_failed`, `checkpoint_load_failed`,
  `onboarding_gates_invalid`, `onboarding_init_failed`,
  `custom_commands_init_failed`, `milestones_load_failed`, `automod_config_invalid`,
  `automod_executor_failed`, `raid_executor_failed`,
  `gateway_runtime_failed`, `gateway_task_panicked`,
  `container_service_failed`, `container_lifecycle_failed`,
  `container_unavailable`. Never paste raw messages, URLs, credentials or
  backup paths into the log.
- `rollback-decision`: at each checkpoint record GO, EXTEND (with new
  deadline), or ROLLBACK. A ROLLBACK row must repeat the previous Worker
  version ID from the header — that is the `<version-id>` the rollback
  dispatch needs. Record evidence-complete closure as soon as every required
  receipt is sufficient; later checkpoint labels impose no idle hold and must
  not be fabricated. At +48 h incomplete remains INCOMPLETE; the cutover lead,
  Release Manager and data lead decide hold/incident/rollback as above. EXTEND
  is a recorded decision, never automatic additional runtime authority.

### Signal thresholds (budgets and rollback triggers)

Numeric budgets the executor applies to the rows above. Thresholds only: this
table installs no monitor and assumes no `/metrics` endpoint; each row names
its source, and observation uses the paths in [cutover.md](cutover.md)
§48-hour watch (read-only polls, deployment events, moderator observations).

Watch cadence follows [cutover.md](cutover.md): short read-only polls on an
internal endpoint (suggested 60 s), plus deployment events and moderator
observations. The keepalive probes `/readyz`
every `KEEPALIVE_SECONDS` (default 60 s) and raises `container_unready_alert`
after 10 consecutive failed samples (≈10 min); see
[container-readiness.md](container-readiness.md). That alert is a finding, not
acceptance.

| Signal | Budget (stay green) | Rollback-trigger value | Source |
|---|---|---|---|
| `readyz` 503 recovery | First 200 within 60 s of a restart or deploy event | 503 sustained past 60 s post-event: freeze writers, investigate; roll back if no recovery path is identified by the checkpoint | [cutover.md](cutover.md) §48-hour watch; B2's actual outage-start-to-verified-recovery criterion is separate ([staging-soak.md](staging-soak.md)) |
| Restart loop | Zero unplanned restarts; each restart RESUMEs from a checkpoint at most 15 min old (or one armed IDENTIFY on first boot), and any termination exits nonzero so the process cannot sit as a health-200 zombie | Any unplanned restart is a finding; a crash loop (consecutive starts never reaching 200, or repeated supervisor restarts): freeze writers, evaluate rollback | [gateway-recovery.md](gateway-recovery.md) (15-min policy, supervision); [cutover.md](cutover.md) §48-hour watch |
| Session-start (IDENTIFY/RESUME) | One session start per clean restart (RESUME on a checkpoint at most 15 min old; first production boot IDENTIFYs via a one-shot armed directive); the executor records every reconnect, invalid session and the current session-start budget | A restart loop consuming the recovery reserve — repeated fresh IDENTIFYs, an invalid-session storm (opcode 9 `d: false`, close 4007/4009), or a budget reading that no longer allows recovery: investigate; roll back if the gateway cannot hold a session | [Discord gateway session-start limits](https://docs.discord.com/developers/events/gateway#session-start-limit); [gateway-recovery.md](gateway-recovery.md); [cutover.md](cutover.md) §48-hour watch |
| REST 429 | 429s at most 10% of REST requests between alert-rule samples (minimum 10 requests); rolling count of 401/403/429 invalid responses under 5000 per 600 s | Breaker open (rolling count at 5000 per 600 s), or the `rest_429_rate` alert firing across consecutive samples after containment: stop the workload, freeze writers; roll back if the new revision caused it | [metrics.md](metrics.md#off-container-scrape-and-alert-rules); [rest-guard.md](rest-guard.md); [runbook.md](runbook.md) Alert: REST 429 |
| REST 5xx and action latency | Single-attempt calls keep their 5 s body-read deadline; 429 `retry-after + 250 ms` honored, 5xx backoff 500…8000 ms across the bounded retry budget; moderation uses one timed attempt; 5xx at most 10% of REST requests between alert-rule samples (minimum 10 requests) | Any uncertain send without a recorded disposition, a route whose `job_consecutive_failures` reaches 3, or the `rest_5xx_rate` alert firing on the deployed revision: freeze that writer and reconcile; roll back if the failing path shipped in this revision | [rest-guard.md](rest-guard.md); [pacing-backoff-acceptance.md](pacing-backoff-acceptance.md); [metrics.md](metrics.md#off-container-scrape-and-alert-rules); [runbook.md](runbook.md) Alert: REST 5xx |
| Bot token | Zero 401s on bot-authenticated endpoints | First latched `token_invalid`: stop retries, freeze writers; no rollback until provisioning is corrected through the governed path | [rest-guard.md](rest-guard.md) |
| Unban queue | Sweep every 30 s (`UNBAN_SWEEP_INTERVAL_SECONDS`), at most 25 jobs claimed per sweep; no due unban left pending across sweeps without a named disposition | Any overdue sanction without a named disposition is a finding; zero unexplained overdue is required for GO at each checkpoint | [member-moderation.md](member-moderation.md); [cutover.md](cutover.md) §§T-minus, 48-hour watch |
| Scheduled jobs | Scheduled jobs: last success within twice the cadence; fewer than 3 consecutive failures. Unban sweep, automod expiry and event-driven session checkpoint: manual checks below | Installed `job_stale` covers only registered cadences, `ticker_stale` covers the two 15 s tickers, `job_consecutive_failures` covers labelled failed completions per job (including `member_unban_sweep` and `automod_expiry` on their own labels), and the coarse `job_unknown_stale` ticket covers a stale nonzero success on any label without a cadence entry. `session_checkpoint` is stale-exempt and records successes only in these job series. A manual failure/stall finding has the same response: freeze the consumer, fix the dependency; roll back if the regression shipped in this revision | [metrics.md](metrics.md#off-container-scrape-and-alert-rules); [manual checks](#scheduled-job-manual-checkpoints) |
| DB pool | Idle connections above zero, below max | Pool at max with zero idle for 3 consecutive keepalive samples: do not restart to free it; freeze writers, fix the holder; roll back if a new query path holds checkouts | [metrics.md](metrics.md#off-container-scrape-and-alert-rules); [runbook.md](runbook.md) Alert: DB pool |
| `db_errors` | Fewer than 3 storage failures between keepalive samples; a counter reset (process restart) skips the window, not proof of health; sustained low-rate failures surface through `job_consecutive_failures` | 3 or more storage failures between samples: correlate the `op` label and recent deploys; do not run SQL probes or restart to clear errors; escalate repeated bursts per the runbook, evaluate rollback if this revision introduced the failing writes | [metrics.md](metrics.md#off-container-scrape-and-alert-rules); [runbook.md](runbook.md#alert-db-errors) |
| `send_admission_blocked` | Fewer than 3 consecutive keepalive samples with new admission refusals; a sample with no new refusals breaks the streak; admission SQL failures count in `db_errors`, not refusals | New admission refusals in 3 consecutive samples: investigate cooldowns and held lanes; do not replay uncertain sends or restart to free the lane; escalate persistent refusals per the runbook, evaluate rollback if this revision introduced the regression | [metrics.md](metrics.md#off-container-scrape-and-alert-rules); [runbook.md](runbook.md#alert-send-admission-blocked) |
| RSS and placement | RSS near the B1 soak-measured floor (~140 MiB, under the ~200 MiB `lite` gate signal) on the shipped `basic` placement; image/binary sizes inside the B1 ceilings (25% image and 40% binary headroom policy) | Sustained RSS growth versus the B1 floor with no attribution, sustained use pressing the placement cap, or any OOM-kill: freeze writers, investigate or roll back | [b1-baseline.md](b1-baseline.md) (`basic` verdict, ceilings); [cutover.md](cutover.md) §48-hour watch; this is a separate production-watch signal, not B2's numeric RSS acceptance |
| Event continuity | Zero unexplained gaps or duplicated effects versus independent moderator observations | Any unexplained gap or duplicated execution is a stop condition: freeze writers, evaluate rollback | [cutover.md](cutover.md) §48-hour watch; [staging-soak.md](staging-soak.md) acceptance |
| Shutdown drain | SIGTERM drain completes inside 35 s (`SHUTDOWN_TIMEOUT_SECONDS` default) | `shutdown_deadline_exceeded` (exit 1): the restart reads the last committed checkpoint; repeated misses block GO until investigated | [configuration.md](configuration.md) |

### Scheduled-job manual checkpoints

At +15 min, +1 h, +6 h, +24 h and +48 h while the watch is open, inspect the current checkpoint's
container logs with these exact JSON-field filters (not the `msg` envelope):

```text
message = "periodic job failed" AND job = "member_unban_sweep"
message = "member unban sweep completed jobs"
```

Keep each failure's timestamp and bounded `error_class`; the completion line carries
`completed` only when work was actually done. Do not copy guild/member IDs into
the watch log. Zero-work successes emit no completion line, and a stalled
attempt emits no failure until it finishes or times out, so **no matching log
line is not success**. Inspect the saved `/readyz` response too:

```sh
jq '.jobs.member_unban_sweep | {running, parked, last_success, consecutive_failures}' readyz.json
```

`last_success` is Unix **milliseconds** (unlike metric timestamps). Compare it
with the read timestamp and prior checkpoint: a parked/missing job is not an
accepted sweep; three failures or no recent success needs a disposition. The
30 s cadence is not an attempt deadline: a sweep may run for up to 180 s, so
investigate a >60 s age with `running`/logs before declaring it stalled.
`job="member_unban_sweep"` is valid per-sweep evidence: `job_consecutive_failures`
fires at 3 on its own label and a stale nonzero success tickets via the coarse
`job_unknown_stale` fallback. `job="other"` remains the shared unknown-name
catch-all, never per-sweep evidence.

For automod expiry, inspect the saved `/readyz` response (there is no
completion log line: the 60 s tick is a no-op success until the gateway builds
the activation, and it only does real expiry work when `TWO_AUTOMOD=1`):

```sh
jq '.jobs.automod_expiry | {running, parked, last_success, consecutive_failures}' readyz.json
```

When `TWO_AUTOMOD` is not `1` the job is not registered and the entry is
absent: record the checkpoint as not-applicable, never green. Otherwise compare
`last_success` (Unix **milliseconds**) with the read timestamp and prior
checkpoint like the unban sweep: three failures or no recent success needs a
disposition. `job_consecutive_failures` fires at 3 on the `automod_expiry`
label and a stale nonzero success tickets via the coarse `job_unknown_stale`
fallback.

For the event-driven session checkpoint, use the
[manual checkpoint queries](voice-cutover-rollback-triggers.md#manual-checkpoint-queries)
for success age, commit traffic and commit failures; there is no periodic
"two cadences" stale rule. For uninstalled multi-window burn alerts, evaluate
[the manual burn windows](error-budget-alerts.md#manual-checkpoint-evaluation)
at each checkpoint. Record missing history or signals as unknown, never green
because an alert stayed silent.

## Removed

As part of moving to deploy-on-merge, the previous gated-release machinery is
gone: exact-SHA manual dispatch with `sha`/`rollback`/`image`/`allow_unstaged`
inputs, writer windows and deploy slots, verify-release gating, the
`workflow_run` promotion chain and daily backstop schedule, the release
reviewer gate, multi-phase protected-release/arm chains, the staging soak and
"staging must pass before production" rule, staging-on-every-merge, and the
reviewed plan/claim/apply chain in `production-migrate.yml`. Historical docs
that describe that machinery (postmortems, drill records, ADRs) are left as
history; do not use them as the current procedure.
