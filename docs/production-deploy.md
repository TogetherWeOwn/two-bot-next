# Production Worker deploy

Every merge to `main` deploys production automatically. There is no staging
soak, no required reviewer, and no SHA input: `.github/workflows/deploy-production.yml`
runs on `push` to `main` and on `workflow_dispatch` (which redeploys `main`
from whichever branch it is run on — only run it from `main`). It follows
t3code's `deploy-relay.yml` shape.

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
   it applies whatever the same run's plan already showed as pending. It
   refuses unless the downloaded manifest and runner match the digest the plan
   job reported as a job output, then takes the host, database and branch from
   that manifest. So it applies only to the database the plan verified, and the
   migrator login must point there.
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
| `production-migrate-apply` | `TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL` (`two_bot_migrator`) | — (the target comes from the plan's verified manifest) |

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

### Recover a release that cannot prove the staging players exited

Staging and production share the Discord player apps, so `promote` stops before
it touches production unless Cloudflare returns a current exit record for every
known staging player. A player is known when its object holds stored data or
Cloudflare lists an instance for it. The stored data stays after a player's first
run. Cloudflare does not document how long it keeps an instance record, so a
known player can have none.

The error names what is missing:

| `Refusing music promote` says | Meaning | Action |
| --- | --- | --- |
| `no instance record (HTTP 404) for N of M known staging music players`, or `missing exit evidence` | Nothing current shows whether those players exited. | Follow the steps below. |
| `is active or lacks current exit evidence (state ...)` | The player runs, or its record does not show an exit. | Find what started the player and let it stop. Then dispatch a new release. |
| `readback is unavailable (HTTP ...)` or `(no answer)` | Cloudflare failed, or refused the token (401 or 403). | For 401 or 403, check that the production token can read Durable Objects and Containers. Then dispatch a new release. |
| `readback is malformed`, `not that player's record`, `inventory is malformed`, `inventory is incomplete`, or `invalid timestamp` | The answer does not match Cloudflare's API reference. | Compare the two and correct `music-deploy.py`. |
| `stale staging player exit evidence` or `serving staging version changed` | Cloudflare's answers changed during the check. | Dispatch a new release. |

A 404, an empty list, a staging pool of 0, the receipt of an earlier run, and
elapsed time do not prove an exit. Do not change the check to accept one.

To give a player without a record a current one:

1. Get approval from the owner of staging playback. The next step plays a test
   track in a TWO Staging voice room.
2. Dispatch `deploy-music-staging` from `main` with `joins` set to `1` and
   `channel_id` set to that room. The run starts the player in staging's first
   slot. It passes only if the runtime reports that this player's container
   stopped.
3. Check that the whole run passed. Its last step sets the staging pool back to 0.
4. Check the release holds. The next step ships every Music change that `main`
   gained since production's last release.
5. Dispatch `release` for the current `main` commit. Do not rerun the failed
   release, because the workflow refuses reruns. `promote` reads the new record
   and waits up to 10 minutes for it to settle.

If the new release reports `no instance record` again, the known player is not
the one that `deploy-music-staging` starts. Leave production as it is. The
remaining proof is `ctx.container.running` inside that player's own object, and
no route reads it without starting a player. A route that does needs a reviewed
Worker change.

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

## Removed

As part of moving to deploy-on-merge, the previous gated-release machinery is
gone: exact-SHA manual dispatch with `sha`/`rollback`/`image`/`allow_unstaged`
inputs, writer windows and deploy slots, verify-release gating, the
`workflow_run` promotion chain and daily backstop schedule, the release
reviewer gate, multi-phase protected-release/arm chains, the staging soak and
"staging must pass before production" rule, staging-on-every-merge, and the
reviewed plan/claim/apply chain in `production-migrate.yml`.
