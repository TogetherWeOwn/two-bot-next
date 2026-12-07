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
failed build. No dispatch, input or reviewer is needed for this; it happens
in the same job.

**Fix forward / redeploy.** There is no SHA or rollback input. To undo a bad
change, merge a revert PR; it deploys automatically like any other merge. To
redeploy the current `main` (for example after a transient Cloudflare error),
run `workflow_dispatch` on `deploy-production.yml` from `main`.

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
it. Only one preview is live at a time (concurrency group `two-bot-preview`);
staging is one Worker, one container and one test guild, so a second `preview`
label waits behind the first.

Removing the label or closing the PR runs `deploy-preview-cleanup.yml`, which
redeploys `main` to staging — skipped while another open PR still carries the
`preview` label, so staging is not pulled out from under it.

Staging database migrations for a preview still go through `staging-migrate.yml`
(unchanged); the preview workflow itself only deploys the Worker and
container.

`release.yml` (nightly/stable) only tags what is actually live: there is no
"staging deploy succeeded" gate, and stable tagging still requires production
to serve the release commit.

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
