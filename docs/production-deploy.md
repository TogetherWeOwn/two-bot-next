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

### When a release cannot prove the staging players exited

Staging and production share the Discord player apps, so `promote` stops before
it touches production unless Cloudflare returns a current exit record for every
known staging player. A player is known when its object holds stored data or
Cloudflare lists an instance for it. The stored data stays after a player's first
run. Cloudflare does not document how long it keeps an instance record, so a
known player can have none. `promote` then refuses at once, also while another
player's record settles, and a record that comes back later does not change that
attempt. If no record is missing, `promote` can wait up to 10 minutes for a new
record to settle. A player that it knew before the wait still needs its own
record after it, also when Cloudflare no longer stores or lists that player.

A release is never a diagnostic. Each attempt uploads `main` to staging again,
and ships it to production if the check passes. Do not dispatch `release` to see
what the check says now. A merge to `main` is also an attempt. While production
lacks a Music change, `deploy-music-auto` dispatches `release` for every push to
`main` that passes CI. Those runs show `github-actions[bot]` as the actor.

The error names what is missing:

| `Refusing music promote` says | Meaning | Before any further attempt |
| --- | --- | --- |
| `no instance record (HTTP 404) for N of M known staging music players`, or `missing exit evidence` | Nothing current shows whether those players exited. | Identify each player, then get current proof of its exit, as below. |
| `is active or lacks current exit evidence (state ...)` | The player runs, or its record does not show an exit. | Find what started the player, let it stop, and read its record again. |
| `readback is unavailable (HTTP ...)` or `(no answer)` | Cloudflare failed, or refused the token (401 or 403). | For 401 or 403, check that the production token can read Durable Objects and Containers. |
| `readback is malformed`, `not that player's record`, `inventory is malformed`, `inventory is incomplete`, or `invalid timestamp` | The answer does not match Cloudflare's API reference. | Compare the two and correct `music-deploy.py`. |
| `stale staging player exit evidence` or `serving staging version changed` | Cloudflare's answers changed during the check. | Find what changed staging. |

A 404, an empty list, a staging pool of 0, the receipt of an earlier run, and
elapsed time do not prove an exit. Do not change the check to accept one.

#### Which player a 404 means

A 404 says that Cloudflare has no record for one object ID. It does not say which
slot that object is, and a second 404 does not either. The answer is the same
when the known player ran again and its record is missing again, when a different
player ran, and when a record disappeared between two reads. Until someone
compares IDs, the player is unidentified. That is not proof that it is a
different player.

Staging names a player object `<guild ID>:<slot>`. Cloudflare lists it by object
ID, and only code with staging's `MUSIC_BOT` binding can turn the name into that
ID, with `idFromName`. A run starts the lowest free slot:

| Staging upload | Pool | Slots it can start | Token in slot 1 |
| --- | --- | --- | --- |
| `deploy-music-staging` with `joins` | 1 | 1 | S2 |
| `deploy-music-staging` with `saturation_channels` | 3 | 1, 2 and 3 | S1 |
| `deploy-music-production` with `action` `staging` and `staging_interactions` | 2 | 1 and 2 | the stored token |
| `music-staging-b3-probe` | 1 | 1, without a process | S2 |
| Any other, including `release` | 0 | none | none |

The last column names tokens, not Discord apps. It is also only current. Until
December 9, 2026, `joins` ran S1 in slot 1, the token that production is said to
use. So neither the slot nor the pool shows which app a known player last used.

Before any release attempt, for each known player without a record, get both:

1. **A positive identity comparison.** The player's object ID equals the ID that
   staging computes for one named slot. If no slot matches, the player is a proven
   mismatch for that guild and those slots, and still needs its own proof.
2. **Current proof that this same player exited.** `promote` accepts only that
   player's own Cloudflare exit record. `ctx.container.running`, read inside the
   object, answers the same question, but no route reads it today and `promote`
   does not accept it.

Then check the release holds. If either item is missing, keep the release held
and leave production as it is.

A `deploy-music-staging` join is not a way to find out. It plays audio in a TWO
Staging voice room, so it needs the approval of the owner of staging playback. It
can give a record only to the slot that it starts, so without the comparison it
says nothing about the known player.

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
