# Production Worker deploy

A merge to `main` changes nothing in production. Once the `Check` of the head of
`main` is green, tag that commit and start a deploy on the tag:

```sh
tag=production-$(date -u +%Y%m%d-%H%M%S)
gh api 'repos/{owner}/{repo}/git/refs' -f ref="refs/tags/$tag" -f sha="$(gh api 'repos/{owner}/{repo}/commits/main' --jq .sha)"
gh workflow run deploy-production.yml --ref "$tag"
```

The production environments give their secrets only to a run on a `production-*` tag, and
only the release app and organization owners can make or move one. So a run on `main`,
also an old one that starts late, gets none of them.

Nothing else starts `.github/workflows/deploy-production.yml`. Before it migrates or
deploys anything, `.github/scripts/release-gate.sh` stops the run when `main` has moved
on or its `Check` has not passed. Tag the new head and start again then; a rerun keeps
the old commit.
There is no staging soak and no SHA input.

Concurrency group `two-bot-production` never cancels an in-flight run
(`cancel-in-progress: false`). One more run can wait, and a newer one replaces it. A
merge during a deploy does not stop it.

## How a deploy works

`deploy-production.yml` has these jobs, and `rollback` for a deploy that fails:

1. **`changes`** — checks the release commit with `.github/scripts/release-gate.sh`.
2. **`migrate_plan`** (environment `production-migrate-plan`) — builds the
   `staging-migrate` binary at the release commit and runs it `--target production
   --plan`: a read-only report of migrations pending on both the cutover and
   store chains. It runs in every deploy.
3. **`live_check`** (environment `production`) — asks Cloudflare which commit
   serves and checks the plan's pending migrations against its code
   ([migration rules](#migration-rules)).
4. **`migrate_apply`** (environment `production-migrate-apply`) — runs
   `staging-migrate --target production --apply` with exactly the pending
   versions the plan reported and the plan's manifest hash. No approval step;
   it applies whatever the same run's plan already showed as pending. It
   refuses unless the downloaded manifest and runner match the digest the plan
   job reported as a job output, then takes the host, database and branch from
   that manifest. So it applies only to the database the plan verified, and the
   migrator login must point there. When migration 0511 is pending it first
   requires the website's leaderboard gate to answer on the public site
   ([why](runbook.md#first-rollout)).
5. **`deploy`** (environment `production`, 15-minute timeout) — renders the
   Wrangler config with `scripts/production_deploy.py render`, runs
   `wrangler deploy --env production`, takes over the gateway with
   `wrangler/scripts/production-ownership-control.mjs`, then checks `/health`
   and `/readyz` on the new build (see below). It posts the `deploy /
   production` commit status and records a GitHub Deployment.

`deploy` needs `changes`, `live_check` and `migrate_apply` (or its skip) to
succeed. A failed plan stops `live_check`, so it blocks the deploy too.

## Environments, secrets and vars

| Environment | Secrets | Vars |
| --- | --- | --- |
| `production` | `CLOUDFLARE_ACCOUNT_ID`, `CLOUDFLARE_API_TOKEN`, `PRODUCTION_OWNERSHIP_CONTROL_TOKEN`, `PRODUCTION_METRICS_SCRAPE_TOKEN` (only `production-metrics-readback.yml`) | repo vars `PRODUCTION_WORKER_URL`, `STAGING_WORKER_URL` (deploy refuses if either is unset, not `https://`, or equal); `TWO_MUSIC_LYRICS_ENABLED` (optional, defaults off) |
| `production-migrate-plan` | `TWO_BOT_PRODUCTION_PLAN_DATABASE_URL` (read-only `two_bot_migrator_ro`) | `TWO_BOT_PRODUCTION_HOST`, `TWO_BOT_PRODUCTION_DATABASE`, `TWO_BOT_PRODUCTION_BRANCH_ID` |
| `production-migrate-apply` | `TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL` (`two_bot_migrator`) | — (the target comes from the plan's verified manifest) |

The `production` Environment's only protection is a deployment policy that admits only
`production-*` tags, as on both migration Environments — no required reviewers. `production-migrate-apply` has no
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

- Actions tab: the `Deploy production` workflow run you started.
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
production still serves the pre-deploy version. It also does nothing when `deploy`
stopped before its `Deploy to production` step, so a manual change made meanwhile
stays. If the rollback job itself
fails, re-run it (it reads the snapshot its deploy attempt uploaded). It does not
undo migrations. The release that adds migration `0514` therefore needs its
[rollback checks](runbook.md#before-migration-0514-and-any-rollback-past-it) before that deploy.

**Recording failures.** Writing the Deployment record and the `deploy / production`
commit status happens after the gate decided. GitHub 5xx answers are retried, and
a record that still fails warns instead of failing the job, so a GitHub outage
never rolls back a healthy deploy.

**Fix forward / redeploy.** There is no SHA or rollback input. To undo a bad
change, merge a revert PR, then tag `main` and start a deploy. To
redeploy the current `main` (for example after a transient Cloudflare error),
make a new tag on it and start `deploy-production.yml` on that tag.

## One bot at a time

Production has one container. `scripts/production_deploy.py render` refuses any other
number than `max_instances = 1`. A new version first
[takes the ownership](runbook.md#persisted-ownership-control), then stops the old container,
and starts the new one only when the old one is not running. An automatic rollback does the
same. So a deploy never runs two bots side by side.

Restart a stopped bot promptly. The bot tries to resume a saved session only within
15 minutes of its last saved checkpoint (`gateway_sessions.updated_at`). Some of that
time may have passed before the bot stopped. Discord can refuse a resume even within
that window. If it does, unsaved events can be lost.

If somebody starts a second bot by hand, it depends on Discord what happens:

- Discord resumes the session for the second bot. Then only the bot that saved last can save
  again. The other one fails its `/readyz` and exits with code 1 after 75 seconds, and that
  repeats after each start. On a successful resume, Discord replays events after the saved position.
- Discord refuses, and the second bot begins a session of its own. Then both bots go on, and
  Discord can send a message to only one of them. Each saves the messages that it gets, and
  the bots answer a text command once. The older one also saves joins, leaves and voice visits
  until the newer one receives its first server list, plus five seconds for delayed events. The
  bots compare joins, leaves and voice visits to avoid duplicate welcomes, goodbyes and visits.
  If a bot lacks the start of a stay, a rapid return or a replay more than five seconds later can
  make the leave ambiguous. After that overlap only the newest bot saves joins, leaves, voice
  visits and anything else. If that bot ends, the other one goes on for two minutes.
  Its next message after that makes it exit with code 1. On restart it can take over the stopped bot's
  session and receive missed events if Discord accepts the resume.
- If the older bot stops before it has saved everything, restart it promptly. It can wait
  up to 15 seconds to see whether the newer bot still runs. If Discord accepts the older
  bot's resume, it replays the remaining events.
- If both stop, the first restart can take over the newer session. Recovery of the older
  bot's unsaved messages can take another minute. It requires both bots to restart within
  the recovery window for their respective checkpoints and Discord to accept the resume.

While both go on — and also with one bot alone after Discord refuses to resume at a start — the
older position stays in a second row of `gateway_sessions`, with a `shard_id` of 1000000 or a
multiple. For the next 15 minutes, a restart waits until the last save is 15 seconds old (measured:
13.2 seconds instead of 0.4). During that wait, `/health` stays 200, `/readyz` returns 503, and no
message is lost. That row has the same columns as the other one. A running
bot of this version removes it 15 minutes after the older bot saved last, or after the second bot
started if that was later. If both bots end, or an older version runs, the row stays until this
version runs again. An erasure, a restore and an import stop both bots. After an erasure no start
uses that row, so messages that only the older bot had, and had not saved, are lost, also those of
other members.

A row of `backfill_cursors` whose `family` begins with `gateway-list:` says when the newest bot got
the list, and in which session. It names no member. The next bot that is second replaces it.
While two bots run, a leave in `events` has `stayBeganMs` in its `metadata`: when the member had
joined, if the bot knows it. That tells one leave that both bots got from two leaves with a quick
return in between. The older bot also marks its leaves with `olderBotLeave`, even when it knows
the stay start. When both bots see a leave with a recorded stay start, the same row gets
`bothSawLeave` so either bot can recognize a quick return. If Discord gave the bots different
start times for that stay, `otherStayBeganMs` keeps the second observation on the matching
join or leave row. Either bot can then recognize the return before the other saves its leave.
The newest bot can then recognize a replay without a known start for up to 15 minutes,
unless a recorded join separates the leaves. A return that neither bot recorded remains
ambiguous.

From #3507 on, even two bots running together keep a member's first three distinct
message timestamps in send order. Messages from that member in the same millisecond
count as one milestone.

A bot from before #3507 keeps the first three that it gets, and never moves one to an earlier
message. Next to any other bot it stores wrong second and third messages, and no bot corrects
them later. `backfill-messages` could, but it
[must not run on a server with tickets](backfill-runbook.md#3-dry-run-and-staged-delete-counts). So never start an
older build by hand on the database that production uses. The ownership covers one Worker, not
a bot that somebody starts elsewhere.

## TWO Music

The Music Worker and its container deploy separately from the bot, through
`deploy-music-production.yml` (actions: `release`, `staging`, `production`,
`drain`, `catalogue-*`). Whatever touches production starts on a `production-*` tag. The tag
of the last deploy will do, because `sha` names the commit to release:

```sh
tag=$(gh run list -w deploy-production.yml -s success -L 1 --json headBranch --jq '.[0].headBranch')
gh workflow run deploy-music-production.yml --ref "$tag" -f action=release -f sha="$(git rev-parse origin/main)"
```

`staging` and `catalogue-staging` start with `--ref main`. The `staging` Environment admits
`production-*` tags as well, because `release` uploads there first.

`release` uploads
staging and then production in one run, which holds the workflow's queue
throughout, so no other staging upload can replace the build it promotes.
It refuses a commit older than production's, and any commit after a drain.
Prefer `release`; separate `staging` and `production`
dispatches (needed to go back or to resume after a drain) can be split by
another run, and `production` then refuses. A rollback to an older commit
lasts until the next `release`, and has
[limits](#go-back-without-losing-queues). Music has no `/readyz`: a release is
proven when Cloudflare serves that run's upload, tagged with the SHA, at 100%
with the committed pool (`music-deploy.py live`).

A release replaces the container, which interrupts any song playing. The player
saves its session to the Worker, and the Worker restores it in the same voice
channel when someone is still listening, without a member command; the log line
is `music_session_restored`, with the milliseconds since the old player was
released. A drain (pool 0) discards saves instead. A release whose old image
cannot save (the first one with this feature) loses the queue, so members run
`/play` again. Prefer a quiet moment for a release.

Two warnings say why a queue did not come back. Neither names a song or a member.

- `music_save_refused`: the Worker did not store the player's save. The last one it
  stored can be restored if it was less than 3 minutes old when the player was
  interrupted, however recent the refusal. `reason` is `too_large` (over 256 KiB),
  `unreadable` (the body broke off or took over 2 seconds) or `malformed`. Refusals in
  a row with the same reason from the same player are logged once. A different reason
  starts a new row. So does a Worker restart, or anything the Worker accepts from the
  player: a save, "nothing queued", or its ended or replaced notice.
- `music_restore_refused`: the new player refused the stored save, and the Worker
  deleted it. `reason` is `malformed`, or `unsupported` when the image cannot restore.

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
Music must stop at once, use `drain`.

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

A release is never a diagnostic. Each attempt uploads `main` to staging again,
and ships it to production if the check passes. Do not dispatch `release` to see
what the check says now.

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
declares it under `[env.production.vars]`, because a release removes a plain-text
variable that the file does not declare. The refusal ends with the first
production release that carries the declaration. If a secret with that name
exists, Wrangler warns and then replaces it.

That replacement removes the secret, so every later release needs the line.
Without it, production builds no music cards and refuses their buttons. Keep the
line in a revert, and merge a forward change instead of releasing a commit without it.
If such a commit is already live, release a newer one that has the line. Do not store
the ID as a secret by hand: that makes a live version without the commit tag, and
`drain` then refuses until the next release.

If production's token moves to another app, change the ID in the same reviewed
release, in `music.wrangler.toml` and in `MUSIC_APPS` in
`wrangler/test/observability-config.test.ts`.
Get the ID from Discord, with the token that production uses. Do not take it from a
token's name. That test refuses any other ID and an ID in any other section, but it
cannot tell who owns the token. With a wrong ID, every music button answers HTTP 401.

`qualify` compares what production declares. It does not prove that production's
stored token belongs to that app, and it cannot see an upload made outside these
workflows. It is not proof of an exit, and `promote` does not read it.

## Migration rules

Migrations must be expand/contract and rollback-safe: the previous release
must still run against the new schema. `scripts/check_migration_rollback_safe.py`
runs in the `Check` workflow on every PR and fails a PR whose migration drops
or renames a column or table, or adds a `NOT NULL` column with no `DEFAULT`.
Ship a contract (drop) migration only in a later release, after no code path
still reads the dropped column. Migration 0511 is a deliberate exception: it
[blocks older builds](runbook.md#roll-back-past-migration-0511) from the
leaderboards because they would show hidden members. Their member erasure, server
purges and backups refuse too. This also holds for the live build between the
migration and the end of the deploy.

A deploy can ship several merges, so
`live_check` runs the same check again before anything migrates. There it asks
Cloudflare which commit serves, takes the applied and pending migrations from the
plan of this run, and runs them in a throwaway PostgreSQL
([how it works](https://github.com/TogetherWeOwn/mausbot-tools/tree/main/checks/live-base)).

When it stops the deploy because the serving code still uses a dropped name, postpone
the drop in the pending migration. Update its `sha256` and `justification` in
`migrations.lock`:

- Replace `DROP COLUMN legacy` with `ALTER COLUMN legacy DROP NOT NULL`. The new code no
  longer fills that column, so a `NOT NULL` left on it would refuse new rows.
- Take a `DROP TABLE` out. Check first that no foreign key or trigger of that table stops
  what the new code writes.
- Leave everything else as it is. The new code can need any of it.

Deploy that, then merge the drop again as a new migration. The `Check` workflow refuses a
removed migration. It can't know whether production applied a changed one. The deploy does
know, and stops when an applied one changed: put its text back.

After a failed migration job use **Re-run all jobs**, or start a new run. **Re-run
failed jobs** stops there, because it would skip the checks in `changes`.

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

When production moved to a single deploy workflow, the previous gated-release machinery is
gone: exact-SHA manual dispatch with `sha`/`rollback`/`image`/`allow_unstaged`
inputs, writer windows and deploy slots, verify-release gating, the
`workflow_run` promotion chain and daily backstop schedule, the release
reviewer gate, multi-phase protected-release/arm chains, the staging soak and
"staging must pass before production" rule, staging-on-every-merge, and the
reviewed plan/claim/apply chain in `production-migrate.yml`.
