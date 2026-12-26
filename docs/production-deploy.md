# Production Worker deploy

A merge to `main` does not deploy production. `.github/workflows/deploy-production.yml` ships one
approved [release candidate](release-candidates.md), and refuses everything else. No approval key
is enrolled yet, so it refuses every run today.

Concurrency group `two-bot-production` runs one promotion at a time, never cancels a running one,
and keeps every waiting one in the queue. The gate refuses a waiting run when Cloudflare serves
another version than the approved one, also of the same commit.

## How a deploy works

`deploy-production.yml` has six jobs:

1. **`worker_live`** — reads the version Cloudflare serves and its commit with the read-only probe token
   (environment `staging`).
2. **`gate`** — accepts the approved candidate, once. Every later job uses only the commit and
   digests it returns.
3. **`migrate_apply`** (environment `production-migrate-apply-release`) — runs
   `staging-migrate --target production --apply` with exactly the pending
   versions of the approved plan and the plan's manifest hash. It
   refuses unless the downloaded plan and runner match the digest from the gate,
   then takes the host, database and branch from
   that plan. So it applies only to the database the plan verified, and the
   migrator login must point there. It also refuses unless `/readyz` answers as the approved version.
   `release-prepare.yml` made the plan, in environment `production-migrate-plan` with the read-only login.
4. **`deploy`** (environment `production-release`, 15-minute timeout) — loads the approved image, renders the
   Wrangler config with `scripts/production_deploy.py render`, checks that Cloudflare still serves the
   approved version, uploads the approved Worker bundle without building anything, takes over the gateway with
   `wrangler/scripts/production-ownership-control.mjs`, then checks `/health`
   and `/readyz` on the new build (see below). It posts the `deploy /
   production` commit status and records a GitHub Deployment.
5. **`rollback`** — see [Recovery](#recovery).
6. **`result`** — records what each scope did and what production answered.

A migration failure blocks the deploy.

## Environments, secrets and vars

| Environment | Secrets | Vars |
| --- | --- | --- |
| `production-release` | `CLOUDFLARE_ACCOUNT_ID`, `CLOUDFLARE_API_TOKEN`, `PRODUCTION_OWNERSHIP_CONTROL_TOKEN` | repo vars `PRODUCTION_WORKER_URL`, `STAGING_WORKER_URL` (deploy refuses if either is unset, not `https://`, or equal); `TWO_MUSIC_LYRICS_ENABLED` (optional, defaults off) |
| `production-migrate-plan` | `TWO_BOT_PRODUCTION_PLAN_DATABASE_URL` (read-only `two_bot_migrator_ro`) | `TWO_BOT_PRODUCTION_HOST`, `TWO_BOT_PRODUCTION_DATABASE`, `TWO_BOT_PRODUCTION_BRANCH_ID` |
| `production-migrate-apply-release` | `TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL` (`two_bot_migrator`) | — (the target comes from the plan's verified manifest) |
| `production` | `PRODUCTION_METRICS_SCRAPE_TOKEN` (only `production-metrics-readback.yml`) | — |

The two `-release` environments need a main-only branch policy, the owner as required reviewer and no admin
bypass. A promotion refuses without them, and a job stops when one of its secrets is missing. They do not
exist yet. The owner creates them, and until the old credentials are deleted, `production` and
`production-migrate-apply` still hold those too. See
[the environments of the release jobs](release-candidates.md#the-environments-of-the-release-jobs).
A review does not name the exact files, so the gate asks for a signature as well.

## Build identity and the `/readyz` gate

The prepare run computes a deploy ID (`YYYY.MM.DD.N+sha7`) and builds it and its
own `build_id` (`<prepare run id>-1`) into the image. They
land in `/readyz` as `build_revision`, `build_id` and `deploy_id`. After
ownership takeover, the gate polls `/health` and `/readyz` every 10 seconds:
first a passing answer (gateway `ready`, revision/build/deploy IDs matching
the candidate) within ~5 minutes, then a run of 6 consecutive passing polls
(~1 minute stable) within a further ~5 minutes. `scripts/production_deploy.py
readyz` grades each answer; a malformed, oversized or mismatched body fails
the poll without echoing the remote value.

## Watching a deploy

- Actions tab: the `Deploy production` workflow run.
- Its `release-result-bot-<digest>` artifact.
- The `deploy / production` commit status on the commit.
- The run summary records the SHA and old/new Worker version IDs.
- `/health` and `/readyz` on `PRODUCTION_WORKER_URL` directly.

## Recovery

**Automatic rollback.** If the `/health`/`/readyz` gate fails after a
successful deploy and ownership takeover, `scripts/worker_container_rollback.py`
restores the pre-deploy Worker version and container image it snapshotted
before `deploy` ran, and re-verifies readiness on the restored build. The run
still ends failed — the rollback restores service, it never certifies the
failed build. It needs no dispatch or input, but **it waits for the owner's review** of
`production-release`, like every job there. See [A rollback that waits](#a-rollback-that-waits). The `rollback`
job runs after `deploy` fails, times out or is cancelled, and does nothing when
production still serves the pre-deploy version. If the rollback job itself
fails, a re-run refuses: its snapshot may be older than what production serves by then. See
[Recover](release-candidates.md#recover). It does not
undo migrations. The release that adds migration `0514` therefore needs its
[rollback checks](runbook.md#before-migration-0514-and-any-rollback-past-it) before the merge.

**Recording failures.** Writing the Deployment record and the `deploy / production`
commit status happens after the gate decided. GitHub 5xx answers are retried, and
a record that still fails warns instead of failing the job, so a GitHub outage
never rolls back a healthy deploy. A re-run of the deploy job refuses and writes neither.

**Fix forward / redeploy.** There is no SHA or rollback input. To undo a bad
change, merge a revert and promote a candidate that contains it. To deploy the same commit again,
prepare a new candidate for it.

### A rollback that waits

GitHub lets a job wait [30 days for an approval](https://docs.github.com/en/actions/reference/limits).
The snapshot is kept for 90 days. A late rollback restores production or ends red with
"production is NOT rolled back". It does that when:

- it cannot fetch the snapshot, unless the deploy reported that it stopped before taking one. A deploy
  that nobody approved, or whose runner was lost, reports nothing, so its rollback ends red too;
- production serves a version that this run did not upload, such as a newer release, a manual
  Wrangler deploy or a changed secret. Every upload carries its run as the tag `run-<run id>`;
- somebody put back only the Worker version, and the container still runs another image.

**Expect the next deploy to wait behind it.** The run holds the group `two-bot-production` until it ends, so
to ship a fix, first decide about the waiting rollback:

- **Approve it.** Production goes back, and a candidate that was prepared for that version still fits.
- **Reject it, or cancel the run.** The failed release stays live. Prepare the fix from there, because
  a candidate for the previous version is refused.

The group does not stop a manual deploy or a dashboard edit. The check above does, up to the moment
the restore starts.

The repository is public, so anybody signed in to GitHub can download the snapshot for those 90 days. It
names the Worker, its version, the container application, its namespace and rollout, the image with the
Cloudflare account ID, the commit and the time. These are identifiers. None gives access without an API token.

## TWO Music

The Music Worker and its container deploy separately from the bot, through
`deploy-music-production.yml` (actions: `release`, `staging`, `production`,
`drain`, `catalogue-*`). A merge to `main` that changes a Music input reaches
Music staging by itself: when CI finishes green on the push,
`deploy-music-auto.yml` dispatches `staging` for that SHA. The inputs are `RELEASE_INPUTS`
without `RELEASE_TESTS` in
`wrangler/scripts/music-deploy.py`. Disable that workflow to stop the uploads.

`release`, `production` and `drain` change production, so each needs an approved
[release candidate](release-candidates.md) for the same commit and action. `drain`
[stops the live version](release-candidates.md#stop-music) without a build. `release` uploads
the approved files to staging and then to production in one run, which holds the workflow's queue
throughout, so no other staging upload can replace the build it promotes.
It refuses a commit older than production's, and any commit after a drain.
`production` promotes a commit that staging already serves. Use it with a recovery candidate
to go back or to resume after a drain. Going back has
[limits](#go-back-without-losing-queues). Music has no `/readyz`: a release is
proven when Cloudflare serves that run's upload, tagged with the SHA, at 100%
with the committed pool (`music-deploy.py live`).

A release replaces the container, which interrupts any song playing. The player
saves its session to the Worker, and the Worker restores it in the same voice
channel when someone is still listening, without a member command; the log line
is `music_session_restored`, with the milliseconds since the old player was
released. A drain (pool 0) discards saves instead. It ships no new code or container. A release whose old image
cannot save (the first one with this feature) loses the queue, so members run
`/play` again. Prefer a quiet moment for a release.

### Go back without losing queues

`release`, `staging` and `production` refuse a commit that does not contain
`42672a4ca8310d3bf000183af439db2499ac66b1` (#3366), the first whose Worker and
player both hand over a saved queue. They also refuse when GitHub cannot say
whether it does. `drain` and `catalogue-*` are not limited. Before that commit:

- **The player has no `/restore` route.** A Worker that calls it drops the saved
  queue, and the idle player holds its slot for 5 minutes. Production has one
  slot, so no other room can play.
- **A Worker older than #3365 never deletes saves,** which hold requester IDs.

To go back further, or to revert part of the resume feature, merge a forward
change. The guard checks history, not behavior: a revert merged today contains
the commit and passes. Its reviewer must check that it keeps:

- the player's `join` command and `/restore` route, which the Worker calls on a
  new player
- the Worker code that deletes saves

To turn the feature off, stop the player from sending saves and keep the rest. If
Music must stop at once, use [`drain`](release-candidates.md#stop-music). It needs an approval, but
no green CI and no build.

If a player already sits idle after it refused a command, `/music play` or
`/music stop` in its voice channel frees or uses the slot. Do not make the Worker
stop every player that refuses: a song another member just queued would stop too.

### When a release refuses because of a staging player

Staging and production share the Discord player apps, so `promote` stops before
it touches production while a staging player might still be running. A player is
known when its object holds stored data or Cloudflare lists an instance for it.

- **It has an instance record:** the record must show that it stopped. `promote`
  can wait up to 10 minutes for a new record to settle.
- **It has no record (HTTP 404):** this is normal. Cloudflare removes the record
  of a stopped player after a while, but the object keeps its stored data. The
  staging player that last ran on December 10, 2026 had no record left on
  December 22. `promote` then asks Cloudflare how many players of the staging
  application run, which is `active` plus `assigned`, and goes on when that is 0.
  Staging serves pool 0 during the check, so none can start.

A release is never a diagnostic. Each attempt uses up its approval, uploads to staging again,
and ships to production if the check passes.

| `Refusing music promote` says | Meaning | Before any further attempt |
| --- | --- | --- |
| `Cloudflare counts N running staging music players` | A staging player runs, and at least one known player has no record. | Find what started it and let it stop. |
| `is active or lacks current exit evidence (state ...)` | The player runs, or its record does not show an exit. | Find what started the player, let it stop, and read its record again. |
| `readback is unavailable (HTTP ...)` or `(no answer)` | Cloudflare failed, or refused the token (401 or 403). | For 401 or 403, check that the production token can read Durable Objects and Containers. |
| `readback is malformed`, `count of running staging music players is malformed`, `not that player's record`, `inventory is malformed`, `inventory is incomplete`, or `invalid timestamp` | The answer does not match Cloudflare's API reference. | Compare the two and correct `music-deploy.py`. |
| `stale staging player exit evidence` or `serving staging version changed` | Cloudflare's answers changed during the check. | Find what changed staging. |

To see when a player last ran, query `containersMetricsAdaptiveGroups` in
Cloudflare's GraphQL API for the staging application, newest minute first.

### When staging refuses to start a player

Before a staging run uploads or starts anything, `music-deploy.py qualify` asks
Discord which app each of the run's tokens logs in as. It reads production's app
from the `MUSIC_BOT_APP_1` variable that the production Worker serves. It refuses
when an app is unknown, when two are the same, or when production changes during
the check. An answer from Discord or Cloudflare that is cut short, does not say
once where it ends, or gives one value twice counts as no answer. So does a
Cloudflare answer that contradicts itself, such as a 404 that reports success or
carries settings. A `release` uploads staging at pool 0, starts no player and
skips it.

`Refusing music qualify: production does not serve one readable Discord app ID`
means that this variable is missing, repeated, not a possible Discord ID, or
stored as a secret, whose value Cloudflare never returns. `music.wrangler.toml`
does not declare it, and a release removes a plain-text variable that the file
does not declare. So these runs stay refused until a reviewed change adds the ID
to `[env.production.vars]`. Get the ID from Discord, with the token that
production uses. Do not take it from a token's name. If a secret with that name
exists, Wrangler warns and then replaces it.

The check compares what production declares. It does not prove that production's
stored token belongs to that app, and it cannot see an upload made outside these
workflows. It is not proof of an exit, and `promote` does not read it.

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

`release.yml` never deploys. A stable release requires production
to serve its commit.

## Removed

The machinery from before December 2026 is
gone: exact-SHA manual dispatch with `sha`/`rollback`/`image`/`allow_unstaged`
inputs, writer windows and deploy slots, verify-release gating, the
`workflow_run` promotion chain and daily backstop schedule, the release
reviewer gate, multi-phase protected-release/arm chains, the staging soak and
"staging must pass before production" rule, staging-on-every-merge, and the
reviewed plan/claim/apply chain in `production-migrate.yml`.
