# Production Worker deploy

`.github/workflows/deploy-production.yml` is the only path that deploys the
`production` Wrangler environment. It runs on manual dispatch, on a completed
`deploy-staging` run on `main`, and on a daily schedule backstop — never on
push or PR. A completed-but-unsuccessful staging run promotes nothing; a green
one promotes the commit of the latest successful staging deploy — never its
own run SHA, so a re-run of an older staging run cannot downgrade production —
after a fresh 30-minute live staging measurement window
(see [Automatic promotion](#automatic-promotion)). The B4 cutover executor
(TOG-9699) dispatches it from `main`. Agents never do. The cutover gates in
[cutover.md](cutover.md) still apply.

**Before the first dispatch**, a repository admin verifies three things. The
first and the branch policy were verified live on 2026-10-03 (commands under
Verification in the change that wrote this); re-check them before dispatching,
since Environment settings can drift.

1. The `production` GitHub Environment has at least one required reviewer
   with prevent self-review on, and restricts deployment branches to the
   single custom branch `main`. Live state checked 2026-10-15: no required
   reviewers, only a branch policy (the owner removed every human approval by
   policy). With `PRODUCTION_AUTO_APPROVE=true` a rollback still runs without
   a reviewer when its target is a verified rollback snapshot (see **Roll
   back**); only the live-SHA cure (`allow_unstaged`) still needs a human
   reviewer.
2. The repository-level `PRODUCTION_WORKER_URL` variable holds the production
   Worker's `https://` URL. It must differ from `STAGING_WORKER_URL`. Keep this
   as the single source for both deploy and passive synthetic checks: remove any
   production-Environment override of the same name. Repository scope is
   required: the `sha guard` job reads it for the live-SHA probe and names no
   Environment, so an Environment-scoped value alone is invisible to the guard
   and every `allow_unstaged` dispatch refuses before probing. The deploy job
   refuses when it is unset, not an `https://` URL, or equal to staging.
3. Add the `production` Environment secrets `CLOUDFLARE_API_TOKEN` /
   `CLOUDFLARE_ACCOUNT_ID`. The pair is Environment-scoped (`staging` and
   `production`) with no repository-scope copies; the production job reads
   only the `production` copies.

The `sha guard` job refuses every dispatch until the Environment has
reviewers and a main-only branch policy. `PRODUCTION_AUTO_APPROVE=true`
excuses only the missing-reviewers refusal, and only when the latest
`deploy-staging` run on the SHA is a completed success; the main-only branch
policy stays mandatory with or without it
(see [PRODUCTION_AUTO_APPROVE](#production_auto_approve)). A live-SHA
takeover redeploy waives staging history, so it still needs human reviewers
even with auto-approve on. A rollback with auto-approve on and no reviewers
runs only when its `rollback`, `image` and `sha` together equal the complete
provenance receipt (`has_previous`, `provenance_complete`) inside a
`production-rollback-snapshot` artifact at most 14 days old, uploaded by a
deploy-production run on `main` of this repository; anything else refuses
(10-20 13:31Z: the designed rollback was refused for want of a reviewer
while production stayed fenced). A job that
names a missing Environment makes GitHub create it with no protection, so the
guard checks before the deploy job can run. This repository is public, so
required reviewers work on every plan; no Enterprise plan is needed.

**Deploy.** Dispatch with `sha` set to the exact full SHA the Release Manager
accepted; a different SHA needs fresh acceptance. The guard's empty-`sha` mode
(Leave `sha` empty to promote the commit of the latest successful
`deploy-staging` run on `main`) is not a release route: that commit can be newer
than the accepted SHA. The newest `main` commit may not have a qualifying
staging run. The guard applies every rule below to the selected
commit and refuses it if its `ci-ok` or `worker check` has not finished green.
The `sha` input takes a full 40-character
commit (or an unambiguous 7-40 character hex prefix, which the guard resolves
to the full commit via the commits API) that is on `main`. That commit needs
successful, completed `ci-ok` and `worker check` runs from GitHub Actions and
a successful `deploy-staging` run. `ci-ok` is the
full verdict over lint, worker checks and every selected Rust/DB test lane;
a green lint-only `check` job is not enough. On a `main` push, `ci-ok` may
attest by [tree identity](../CONTRIBUTING.md#tree-identical-reuse-on-main).
The guard enumerates the `check.yml` push runs for the exact SHA without a
success filter (a scheduled check run is never release evidence), selects
the newest run number,
and requires its **current attempt** to be completed/success. Both `ci-ok` and
`worker check` must be completed/success jobs in that attempt, with check-run
URLs, SHA, suite and GitHub Actions App identity bound to those jobs. An older
green aggregate cannot authorize a newer queued, running, failed or cancelled
run that has not created its aggregate yet. Missing metadata, incomplete
pagination and a run/attempt change during validation fail closed. If a partial
rerun omits a required job from the current attempt, rerun **all jobs**; do not
reuse the earlier attempt's receipt. The summary records the admitted run/attempt.
Staging runs queue in a single concurrency group, so an intermediate commit may
never stage; the empty-`sha` promotion picks the latest one that did. A merge
does not prove staging deployment or qualification. Consult `deploy-staging.yml`
at the relevant ref for its triggers, and verify completed qualifying evidence
for the intended exact `main` SHA. If evidence is absent, keep promotion held
and follow the separately authorized [qualification/recovery procedure](staging-rollout-gate.md#full-window-workflow-and-recovery-semantics).
After the reviewer approves (or the automated approval passes), the job:

1. checks out exactly that commit and re-verifies that it is on `origin/main`;
2. admits the exact certified staging artifact, preserves its container digest
   in the production image repository, renders production-only bindings and runs
   `wrangler deploy --config <rendered> --env production --message <sha> --no-bundle`;
3. writes the SHA and the old and new Worker version IDs to the run summary;
4. gates on `/health` 200 and on `/readyz` reporting this SHA (see
   [Build identity and the `/readyz` gate](#build-identity-and-the-readyz-gate)).

Before step 2, a schema gate runs the read-only `production-migrate plan` on
the guarded SHA through the no-reviewer `production-migrate-plan` environment
and refuses a new build when either the cutover or store migration chain is
ahead of its production ledger (`pending_before` or `pending_store_before`).
Apply the named pending versions through the manual `production-migrate`
apply dispatch with independent approval of the exact plan, then re-dispatch. A rollback and a
live-SHA takeover redeploy serve no new schema and skip this gate job
(guard-validated modes only; the production job accepts exactly those),
so recovery never waits on it.

For a new build, `production_schema_gate.py` accepts only the existing
`runner_version=1` read-only `mode=plan` report for `migration_target=production`,
the exact canonical lowercase 40-hex requested SHA and `role=two_bot_migrator_ro`,
with strict integer zero apply counts. Returned host/database/branch fields
must match independently verified, normalized environment pins; neither the
manifest nor raw untrimmed variables are a replacement identity oracle. Both
pending arrays must be strictly increasing positive i64 integers. Minimal,
malformed or contradictory evidence refuses before publication. Valid clean
and drift reports are saved atomically; errors publish no new evidence.

The terminal stdout line is JSON with stable `verdict`, `code` and `next_action`:
`schema_clean` exits 0, `schema_drift` exits 1, input/binding/manifest refusals
exit 2, and subprocess/execution/output errors exit 3. The script's existing
recovery-only invocation returns `recovery_waived` (not `clean`) without a DB
read. Connection warnings remain advisory. See the shared
[code/action and evidence contract](runbook.md#schema-gate-evidence-and-terminal-results)
for exact remediation tokens; no raw child stderr, rejected values, exception
text or traceback is relayed. No apply path, target scope or waiver is added.

Before step 2, a role gate also runs the read-only `two-bot db roles verify`
on the same `production-migrate-plan` binding and refuses a new build whose
grants lag the migrations. Migrations create tables but grant nothing: the
2026-10-16 deploy applied migrations 0424–0441 without reapplying the role
plan, the runtime role lacked grants on the new tables (SQLSTATE 42501), and
the gateway crash-looped while the schema gate stayed green. After every
`production-migrate` apply outside a protected atomic bundle, the operator
reapplies the full role plan (`two-bot db roles plan`). The gate requires zero
findings in both cases.
The exact 0483–0502 Cutover expansion and Store 0490 commit both ledgers,
Web contract 1.3 and the new-object grants in one protected transaction.
Its trusted runner uses the reviewed source through Cutover 0502 and Store
0490 and compares the candidate role matrix with the pinned expansion matrix.
The source projection hashes still cover every migration in the admitted source.
A failed check before commit rolls back the transaction. If the commit outcome
is uncertain, reconcile both ledgers, contract and roles before retrying.
After a committed expansion, roll back the Worker and image while retaining
the compatible schema. Use the verified provider backup if database recovery
is needed.
Rollback and live-SHA redeploy skip this gate job the same way (they
serve no new-table grants), so recovery never waits on it either. Applying
the role plan stays an operator/host action; the gate is read-only.

Operator setup (once): create the non-secret vars
`TWO_BOT_PRODUCTION_HOST`, `TWO_BOT_PRODUCTION_DATABASE` and
`TWO_BOT_PRODUCTION_BRANCH_ID` (on the `production-migrate-plan` environment)
with the pinned production endpoint host, database name and PlanetScale
branch id, and confirm the
`production-migrate-plan` environment exposes the read-only
`TWO_BOT_PRODUCTION_PLAN_DATABASE_URL` secret. Until the pins exist the gate
fails closed on new builds (rollback and live-SHA redeploy still run).

**Roll back.** This dispatch is the single production rollback method. A rollback,
and a redeploy of a prior good commit, must always set `sha` explicitly: an empty
`sha` promotes the latest staged commit, which during an incident is usually the
build that just broke production (the guard refuses a rollback without `sha`).
Dispatch again with `rollback` set to the previous version ID
from the failed run's summary, `image` set to the previous container image
digest from the same summary's rollback-snapshot line, and `takeover: true`
(the default).
Set `sha` to the commit that version was built
from (full SHA or an unambiguous 7-40 character hex prefix; the guard resolves
a prefix and records the full SHA): take all three from that summary line, which the pre-deploy snapshot
(the provenance receipt) fills in. Use that line only when it names all
three (`rollback`, `image` and `sha`): a line without `sha` is not a
complete receipt, and a manual rollback must not be dispatched from it.
The three inputs are validated as one
receipt before anything is restored: the rollback script refuses unless the
Worker version's stamped deploy message (`wrangler deploy --message <sha>`)
equals `sha` (the resolved full SHA), the version appears in the 100%-serving deployment history,
and the image comes from a completed rollout, or a replaced one whose
record shows every step completed and every instance updated (a rollout
can be replaced before it finishes, so status alone never proves the
image served). A merely CI-green SHA paired
with the wrong version therefore refuses before traffic moves instead of
failing the gate after the restore; do not widen the guard to admit one.
The `/readyz` gate after rollback must report that revision and a ready
gateway. All production rollback paths require both Worker versions to be
stamped. Crossing Cutover 0480 or releasing its reserved fence requires
protected recovery. If the apply outcome is uncertain, follow the
[interrupted release handoff](#interrupted-protected-release). Keep
every serving version stamped: a secret change publishes a new Worker
version too, so stage secrets with `wrangler versions secret put --env <env> <KEY>
--message <sha>` — where `<sha>` is the SHA of the last successful deploy
(the run summary's `SHA:` line, or the live `/readyz` `build_revision`),
not the pre-deploy snapshot's `serving_sha` (that snapshot describes the
version being replaced, so stamping with it would label the new version with
the previous build's SHA and trip the post-restore gate) — then deploy that
staged version with `wrangler versions deploy --env <env>`, on staging
and production alike. Precheck first: `versions secret put` builds on the
newest-created version (`PATCH .../versions/latest`), not necessarily the
serving one. Confirm the last block of `wrangler versions list --env <env>`
(the list prints oldest first, so the last block is the newest version)
is the serving version (same id as `wrangler deployments status --env <env>`);
the stamp is the SHA that serving version was built from (its
`workers/message`, or the live `/readyz` `build_revision`). If they differ
(after an auto-rollback, a manual rollback, or a `versions upload`), do not
stage secrets — redeploy the intended SHA through the workflow first, then
stage. A secret-change version created by `wrangler secret
put` or by a `versions secret put` without `--message` carries no stamped
SHA and can never form a receipt. If the pre-deploy snapshot records
`serving_sha: None`, the serving version is unstamped: stamp it (secret
change with `--message` as above) before the deploy the snapshot precedes,
or the next manual rollback to it will refuse. The
rollback passes the same guard and the same Environment approval, except the
guard never needs deploy-staging history for a rollback: aged-out staging
runs must not block recovery. It needs no human reviewer when
`PRODUCTION_AUTO_APPROVE=true` and the three inputs match a verified
rollback snapshot (above) — the summary line names all three, so a rollback
dispatched from it always matches; the guard records the snapshot's run in
its summary. The step restores BOTH the named Worker version
and the named container image (a Worker-only rollback leaves the new image
serving), hands ownership to the restored version, and requires the same
stable gateway-ready gate. Without the takeover the fence stays held,
fenced answers carry no build fields, and the gate fails without being a
rollback signal. A standalone `wrangler rollback` outside this workflow is
superseded as a production rollback path: it restores the Worker version but
not the container image.

**Event-social recovery.** A failed first activation can leave the pair on
the newest inactive Worker version after the protected rollback restores a
version with the sender off. The next ordinary upload refuses the mismatch
before changing traffic. Either run a fresh reviewed activation with
`enable_event_social=true` or stage removal of both
`TWO_EVENT_SOCIAL_WEBHOOK_URL` and `TWO_EVENT_SOCIAL_WEBHOOK_SECRET` with
`wrangler versions secret delete --env production <NAME> --message <sha>`.
Use the SHA stamped on the newest uploaded version. That command stages the
removal while the rolled-back version keeps serving. Confirm the active and
newest versions and script secret listing agree that both names are absent,
then use the normal protected deploy.

**Stale bot, live SHA.** When the bot is stale but the live build is good
(the owner's first-response cure), re-serve it without staging history:
dispatch in deploy mode with `sha` set to the currently live commit,
`takeover: true` (the default), and `allow_unstaged: true`. The guard still requires the
SHA on main with green `ci-ok`/`worker check` and the operator's confirmation
that the SHA is live; it waives only the staging-history check. Like a
rollback, it still needs a human Environment reviewer and is refused without
one even with auto-approve on. Anything else
(a new build) always needs its staging run.
Coverage: the rehearsal log in
[cutover-rollback-runbook.md](cutover-rollback-runbook.md#7-staging-rehearsal-log)
is a dry-walk that checked this route without executing a rollback or deploy;
the staging rollback drill
([ci-security.md](ci-security.md#staging-rollback-drill-manual)) rehearses
fence, unforced deployment with immediate Durable Object update, takeover and
restore, which matches this dispatch's rollback immediate Durable Object
update. The deploy-mode path with a prior good SHA has no
production drill record.

## Automatic promotion

Keep `PRODUCTION_AUTO_PROMOTE_DISABLED=true` while Statbot capture is live.
Dispatch `statbot capture budget` while the staged release commit is the head
of protected `main`. After the run and its `capture-budget` job succeed on
attempt 1, dispatch `deploy-production` from protected `main` with the full
release `sha`, `enable_statbot_capture=true`, and the numeric run ID as
`statbot_budget_run_id`. Keep the other
inputs at their defaults, including `takeover=true` and `cutover_hold=false`.
The protected rollback restores the pinned Worker version and container image
together, including their capture bindings.

While Statbot capture is off, a green staging commit reaches production
unprompted. The workflow starts on every completed `deploy-staging` run on
`main`, and daily as a backstop for a missed trigger, expired hold or incident
pause. Staging admits the tested CI image before deploying current source.
An automatic run is exactly the empty-`sha` manual dispatch — the commit of
the latest successful staging deploy — with takeover on, so the owned probes
can certify it. Every guard still applies to it, including the exact-SHA staging
user-flow synthetic: the guard refuses unless the `staging user-flow
synthetic (exact SHA)` job succeeded in the staging run and attempt it
promotes (see [the synthetic runbook](synthetic-user-flow.md#promotion-prerequisite)).
These skips keep it green while deploying nothing:

- the triggering staging run did not succeed (`staging-not-green`);
- the current `check.yml` attempt is still running on the target
  (`ci-pending`); the daily backstop retries and a completed red CI still
  refuses;
- the dedicated automatic-promotion disable is set (see below);
- the hold variable is still in the future (see below);
- the target is already live: production `/readyz` already reports the SHA;
- the live build already contains the target (`older-than-live`): an older
  build never replaces a newer one automatically, so a re-run of an older
  staging run cannot downgrade production (intentional downgrades stay an
  explicit operator rollback, which also serves the older container image).

A guard skip or a pre-deploy recheck skip also runs the
**`production promotion skipped (<reason>)`**
job, emits a warning, and uploads the JSON artifact
`production-promotion-skipped-<run_id>-<run_attempt>`. Its receipt contains
`outcome: "skipped"`, `reason`, the target `sha`, `run_id` and `run_attempt`;
the job exposes `outcome` and `reason` outputs too. Watchers must inspect this
named job/check (or its receipt), not count successful workflow runs as
successful deploys. For example, the jobs API for a run shows a completed
`production promotion skipped (ci-pending)` check when a new CI attempt
started during staging. Alert on repeated deferrals without a newer
verified production revision; `live` and `older-than-live` are intentional
no-ops. These markers do not waive gates or turn a failed gate green. An actual
rollout still needs the successful `production` job, immutable promotion
evidence and a matching live `/readyz` revision.

Otherwise the `soak` job takes the canonical `staging-lifecycle` lock,
acquires a 40-minute run/attempt grant for the guarded SHA and proves readiness
before the baseline. Automatic promotion and manual staged takeover measure a
**fresh full 30 minutes** after that baseline, rechecking exact-build readiness at most every minute
and at the boundaries. Historical staging-green age, runner queues and idle
time supply no credit; the guard's historical remainder is advisory only.
The 30min interval is required continuous coverage on the same exact build and
process incarnation, not an arbitrary wait; no shorter equivalent is supported.
Required qualification for the earliest automatic exit is that coverage, at
least 10 judged requests, the final pinned user-flow/readiness/original-grant
proof and confirmed release. These are policy requirements, not a claim that
the shipped gates enforce all of them.

The production regression consumer refuses `insufficient_data`: the baseline
and final counters must have a valid matching process identity, a consistent
counter delta and at least ten judged requests in that delta. A measured
post-restart regression still refuses. The separate diagnostic
`wrangler/scripts/promotion-error-gate.mjs` retains its warning-only behavior;
it cannot authorize production. A successful workflow alone is not release
approval, and existing holds remain in force.
Manual cutover-hold deploys retain their no-delay policy but use the same finite
grant, baseline, final sample and release. Rollback and live-SHA cures skip
the staging holder entirely. A superseded SHA refuses before acquisition;
select the current verified candidate on the next promotion rather than
starting a different build under the old candidate's authorization.

The reusable soak holds the non-cancelling `staging-lifecycle` lock across
baseline, one inherited voice exercise, measurement and release. Native expiry
is still required if the runner disappears; `always()` alone is not cleanup
proof. The original absolute expiry never moves. The grant remains capped at
40 minutes; the 50-minute finish timeout is not a lock cap. It leaves time for
checkout/setup, stop and evidence rather than cancelling cleanup at the grant
cap. Startup readiness can consume up to five minutes before the fresh
30-minute interval; final sampling and original-grant readiness must still finish
before expiry. A slow/unhealthy candidate that exhausts the grant fails closed;
the extra job time never authorizes more sampling or extends the grant. Native
expiry remains necessary if setup/provider calls exhaust the job budget.
Startup≤5min, original non-renewing grant≤40min and job≤50min are maxima, not
additional runtime authorization. Insufficient count, reset/restart, no bearer,
changed build or unknown release is not rate PASS. At grant/budget exhaustion,
fail closed, retain evidence and safely release or expire; hold and route the
missing proof rather than renew or promote. This holder does not authorize B2.
Lifecycle NDJSON and available
measurement JSON are always retained as
`staging-soak[-start]-<run_id>-<run_attempt>` for seven days. Automatic soak runs
outside `deploy-production`. Protected attendance dispatch holds that lane
through soak and recovery, so operator rollbacks queue behind it. A `recheck`
job waits for the soak and both gates, then re-reads the disable, the hold,
the live revision and the active dispatches immediately before the deploy: a
disable set, a hold set, a target gone live or stale, or an operator dispatch queued, waiting or in
progress while the gates built or the soak slept skips green instead of
deploying through the incident. A failed soak fails closed into no deploy, an unreadable
dispatch list skips green (the backstop retries), and a cancelled run never
deploys. Inside the lane, the recheck fails red before mutation if promotion
is blocked or the serving snapshot has no stamped SHA. The run then
deploys through the same schema gate, roles gate, readyz gate and error-rate
gate as a manual dispatch. Automatic runs need either
`PRODUCTION_AUTO_APPROVE=true` or Environment reviewers (which pause the run
for approval); without either the guard refuses.

Hold: the repository variable `PRODUCTION_AUTO_PROMOTE_HOLD_UNTIL` holds
automatic promotion until an ISO-8601 UTC expiry (empty means no hold).
Manual dispatches ignore it. An unparseable hold refuses the run instead of
promoting through it. Setting or clearing the hold is an operator action;
like `PRODUCTION_AUTO_APPROVE`, who set it and why needs a CEO and CISO
decision first. After a manual rollback, set the hold until the incident is
resolved: otherwise the next automatic run re-selects the staged build that
was just rolled back and redeploys it (the live check only skips builds the
live revision already contains, and a rolled-back target is newer than live).

Non-expiring disable: the repository variable
`PRODUCTION_AUTO_PROMOTE_DISABLED` is the durable replacement for an
expiry-only hold. Only the exact value `true` disables automatic promotion;
any other value (including unset/empty) is off. With it set, an automatic
run that otherwise passes the guard skips green
before the soak with reason `auto-promote-disabled` (a guard refusal stays
red and deploys nothing, as before), and the pre-deploy `recheck` re-reads
it after the gates/soak so a disable set before that checkpoint still
skips instead of deploying. The `production` job consumes the recheck
outputs and does not re-read the variable: the residual window between the
recheck checkpoint and production start is the same one the timed hold
already has. The live `production` Environment currently has no
`required_reviewers`, so there is no approval-wait window today; if
reviewers are ever added, an automatic-only fresh re-read at production
start must be added before relying on this control. The workflow and its triggers stay enabled (no scheduled/
backstop entry point is removed, no shared credential is touched), and
manual dispatches ignore the disable entirely: deploy, rollback and
live-SHA takeover with `takeover` keep working, and every QA/RM and
exact-SHA gate still applies to them. Re-enable only after a recorded RM
rollback/S2 PASS and all remaining exact-SHA qualification/release/incident
gates, separately controlled — never by automatic expiry. Do not use a
far-future `PRODUCTION_AUTO_PROMOTE_HOLD_UNTIL` timestamp as a surrogate:
a date guard stops holding at its expiry even if PASS is absent. Setting
or clearing `PRODUCTION_AUTO_PROMOTE_DISABLED` is an operator action
(record the effective-setting readback and the `updated_at` timestamp);
code alone does not flip the live setting.

### Voice Seeding activation

Before enabling Lobby Starter, Rooms Sparked, or automated `#voice-lobby`
cards in production, verify that the live Privacy Policy includes the Version 9
Voice Seeding disclosure at
[togetherweown.com/privacy](https://togetherweown.com/privacy) and
[`/privacy.md`](https://togetherweown.com/privacy.md). Confirm that the serving
production revisions include all five bot slices and both web slices.

Ship the baseline with production `TWO_RETENTION_MODE = "dry-run"` (unset
also means dry-run) and `TWO_VOICE_LOBBY_BEACON_P0` unset. Enable Execute in a
separate protected release after the baseline is live.

Before the retention-only release, check the production Worker's live binding
names, including secrets, and record that `TWO_VOICE_LOBBY_BEACON_P0` is absent.
While the live policy predates Version 12, confirm `V12_EFFECTIVE_AT` is also
absent from the production bindings and release config. The three-year
moderation sweep begins only when that policy takes effect. Review a dry-run
`retention_run` from the serving revision for the expected expiry backlog.
If guild purges are pending, confirm they target departed guilds before
enabling Execute. Worker and image rollback cannot restore deleted rows.

Verify `TWO_RETENTION_MODE=execute` with a successful production Workers Logs
`retention_run` event showing `mode=Execute` for the retention-only revision.
Then set `TWO_VOICE_LOBBY_BEACON_P0=1` in the tracked production Wrangler vars
and deploy through the protected workflow. Keep this flag out of Worker
secrets so a later deploy uses the tracked value. Verify Execute again on the
activated revision. Check the first Spark writes using only a row count and
the earliest and latest `recorded_at` timestamps in `voice_spark_events`.

To switch off capture while keeping expiry active, use the protected rollback
to the previously verified retention-only Worker version and container image.
Verify the restored Worker has no P0 binding. Remove the tracked P0 setting
before the next promotion and keep automatic promotion disabled until a
flag-off revision is eligible. Existing Spark rows remain subject to expiry.
The approved rollout uses the published policy without a Discord
`#announcements` post.

## Restore evidence for release approval

When the [production release gate](../CONTRIBUTING.md#production-release-gate)
requires a restore rehearsal, identify the fresh provider backup and the exact
temporary copy in the evidence given to the release reviewer. Record Bot's
affected reads under its runtime role and Web's affected reads under its reader
role on that copy. For the attendance release, record both apps' reads before
apply, after apply and after the exact reviewed inverse. Match the inverse to
the release plan and record its confirmed outcome on the same copy. Keep app
egress disabled and use fresh credentials for the copy. Record UTC timestamps
and outcomes for the rehearsal and cleanup. For data read from the copy,
record only counts, IDs and checksums.

Verify cleanup independently of the delete and removal operations. Record the
provider readback that the exact copy is absent and a separate readback that
all temporary credential entries are absent. Take both readbacks after the
last app read and on the UTC day of the restore. If the release is retried
with a fresh restore, match the role, inverse and cleanup observations to that
copy and its rehearsal times. A previous copy's reads or absence checks leave
the current evidence incomplete, even on the same UTC day. Give the release
reviewer the current packet for approval. See the
[synthetic handoff example](backup.md#synthetic-release-restore-handoff).

## Rollback-target preflight

Every ordinary promotion proves its rollback target before anything in
production changes. Right after the pre-deploy snapshot, the `production` job
runs `scripts/rollback_target_preflight.py`, which refuses the promotion
(the run fails red, nothing is deployed) unless:

- the snapshot names a complete receipt: a previous serving Worker version,
  the Git SHA it was deployed from and its container image digest (a first
  deploy, an unstamped version or split traffic has none);
- live Cloudflare state still binds that receipt, with reads only: the same
  check the rollback runs before any restore;
- the registry still holds the image digest (`docker manifest inspect` with
  a 15-minute pull-only credential);
- no migration added since the serving SHA is backward-incompatible, and the
  serving SHA is an ancestor of the candidate (see
  [migrations.md](migrations.md#rollback-compatibility-at-promotion)).

Its receipt (version, image, SHA, the migrations it checked, refusal codes)
goes to the log and the run summary; it never carries SQL text or API
bodies. A rollback and the live-SHA redeploy skip it: recovery never waits on
it. The Release Manager exercises the restore path with the [on-demand staging proof](#on-demand-staging-proof)
once per bot production release, after deploying the candidate to staging.

## Shared Bot and Web production window

Bot and Web share one production database, so they take turns on steps that
change it. The shared window covers only those steps:

- schema or data migrations;
- a database backup, restore or branch;
- a change to database roles or database secrets;
- database recovery.

**Worker-only releases skip the window.** A Bot or Web release that applies no
migration and changes nothing in the shared database deploys on its own
schedule. It runs its own [post-deploy watch](#post-deploy-watch) for at least
30 minutes and records one line in both the Bot and Web release logs in the
private coordination record. It neither waits for the window nor holds it, and
it still follows the
[production release gate](../CONTRIBUTING.md#production-release-gate). If a
Worker-only release turns into a database step, for example a recovery that
needs a restore, stop and take the window first. While the other team holds
the window, automatic promotion stays held, so a Worker-only release goes out
by manual dispatch (see the readback rule below).

For a database step, both teams acknowledge in the private release
coordination record who has custody and which team is holding its own
database steps. The team with custody records its actual start and expected
end when the run is admitted under the existing
[production release gate](../CONTRIBUTING.md#production-release-gate).

- **Abort before dispatch.** Verify that no production run was dispatched and
  no production change occurred. Confirm that any temporary controls set for
  the attempt are cleared and any held runs are reconciled. Explicitly tell
  the other team that the attempt was abandoned and the window is released.
- **After dispatch.** Keep custody through the required
  [post-deploy watch](#post-deploy-watch), any recovery, and verified cleanup.
  Record the outcome and explicitly tell the other team when the window is
  released. Keep custody while recovery or cleanup remains unresolved.

Before admitting its run, the receiving team reads back the current custody
agreement and both teams' production run status. Verify that automatic
promotion for the team standing down is held. When Web takes custody, read
back Bot's existing [automatic promotion disable](#automatic-promotion).
Automatic promotion stays held for the whole window because a promoted
commit could carry a migration. During that hold the standing-down team ships
a Worker-only release by manual dispatch of its exact SHA after confirming it
carries no migration or database change; that run is not a conflict.
Confirm there is no conflicting database step queued, approval-pending or
active, and no conflicting watch, recovery or cleanup. If the readback is unclear, keep production
changes on hold and reconcile with the other team. A later attempt uses
fresh coordination.

### Resume a deferred window

Record the deferral, last confirmed run state and who will resume the release
in the private coordination record. If deferring before dispatch, follow the
abort checks above and have both teams acknowledge the handoff of the window.
If a run was dispatched, use the after-dispatch rule above. Carry forward the
pinned release plan, full candidate SHA and artifact identity, rollback plan,
and original receipt links with producer run, attempt, digest and expiry where
applicable. Keep credentials, raw responses and member data out of the record.

- **Carry forward exact-candidate evidence.** Keep CI and PR review evidence,
  staging deploy and smoke results, and immutable artifact receipts while the
  selected workflow still admits them for the same candidate. For Bot, verify
  the current qualifying staging attempt and its
  [promotion certificate](#build-identity-and-the-readyz-gate). The protected
  Bot migration workflow checks the original plan artifact, a matching fresh
  plan and a still-valid approval check. A prior production migration dispatch
  supersedes the plan if GitHub created it at or after the plan run's creation
  time and its first attempt started a non-skipped apply job. For Web, recheck the
  candidate's staging deploy and E2E evidence against the serving version and
  soak. Where applicable, revalidate the exact
  [Kit cutover packet and proof](https://github.com/TogetherWeOwn/two-web-next/blob/main/docs/kit-cutover-release.md#protected-release-and-recovery).
  Replace expired, superseded or mismatched evidence through the applicable
  workflow before proceeding.
- **Refresh evidence for the new attempt.** Recheck custody, run status and
  the standing-down team's promotion hold for the new window. Re-read the
  serving versions, rollback target and any applicable live ledger, roles or
  writer ownership through the normal preflight. Let the protected attempt
  collect its own measurements, including Bot's fresh promotion soak where
  required and Web's attempt-bound staging sample and production baseline.
  Before data or schema changes, take and verify a fresh provider backup and
  bind any required [restore rehearsal](#restore-evidence-for-release-approval)
  to that backup and its new copy. Follow the
  [production release gate](../CONTRIBUTING.md#production-release-gate) for
  approval bound to the current plan and evidence. Use a fresh protected
  dispatch for an authorized staged Bot promotion. After dispatch, use that
  rollout's smoke and [watch results](#post-deploy-watch) before returning custody.

## Protected attendance release ownership

Before dispatch, qualify recovery of the retained Worker and container image
under the [production release gate](../CONTRIBUTING.md#production-release-gate).
Match the retained container's runtime revision to the serving Worker's SHA.
Use a manual attempt-one dispatch from protected `main` with the exact staged
SHA, reviewed plan run ID and release pins. Keep automatic production promotion
disabled. The plan binds the database restore proof and the retained pair.

For the serving predecessor built from `d314f4c63ecbea263aa953bc8a649a444a97da7c`,
the release uses the Worker's existing epoch-fenced `fence` and `takeover`.
Cloudflare readbacks before and after each change must agree on the pinned
Worker at 100% traffic and its completed, pinned image rollout. The
authenticated ownership read must show the expected actor and next epoch
before the workflow proceeds. Recovery only releases ownership after it
proves the original database state or authenticates the completed inverse.
The candidate and other retained Worker revisions use the exact protocol.
The release gate uses exact-SHA staging qualification and the database
restore rehearsal on a temporary copy. Any isolated PRE work below is a
separate staging procedure.

## Interrupted protected release

If a protected attendance release fails or is cancelled after it may have
stopped the writer and the database apply result cannot be verified, stop
and notify the operator responsible for the release task immediately. A failed
or cancelled job, a missing forward receipt, or a stop intent alone leaves
the outcome unknown. Leave any ownership fence in place. Do not use Actions
**Re-run jobs** or dispatch another release, apply, redeploy or ordinary
rollback. Avoid manual SQL, ownership release, startup-capable probes and
changes to the production Worker version, secrets, container image or traffic.

Have the release operator confirm that `PRODUCTION_AUTO_PROMOTE_DISABLED=true`
and keep it set while the handoff is open. Record the effective setting and
update time. Report any other value or missing readback immediately. An
expiry-based hold can lapse during the handoff.
[Automatic promotion](#automatic-promotion).

Use the original run's GitHub Actions page to preserve and hand off the
following evidence while it is available.

- Record the original protected `deploy-production` run URL and ID, attempt
  number, workflow ref and full workflow SHA, candidate SHA, and terminal
  conclusion or last observed status. Link the prepare/STOP and apply jobs.
  Record the last completed step and the conclusion of each relevant step,
  including the forward receipt upload. Mark missing evidence explicitly.
  Report any still-running origin or other queued or active production run to
  the release operator for coordination. Leave any in-flight apply alone.
- Preserve the reviewed plan run and its approval, candidate staging archive
  and image digests, and the pinned predecessor's Worker version, SHA and
  image digest. Keep any existing preflight, stop intent, stopped-writer,
  runner, and forward result artifacts. Include the last recorded ownership
  actor and epoch, and any classification, inverse, or restart receipts from
  a prior recovery attempt.
- Record each artifact's producer run, attempt and job, artifact name and ID,
  archive SHA-256 and expiry when available. Preserve the original artifacts
  in GitHub Actions and call out the earliest expiry for required evidence.
  Keep sanitized job evidence in the approved release record. Any saved copy
  is for audit only. Recovery authenticates the original run's artifacts.
  Keep credentials, database contents and raw provider responses out of the
  handoff.

Report the database outcome and writer state as unconfirmed wherever proof
is missing. The release operator owns reconciliation through the existing
[production release gate](../CONTRIBUTING.md#production-release-gate). If a
protected recovery workflow is unavailable or the evidence is incomplete,
keep the handoff open and the release held.

### Recovery after the protected workflow ships

Use a fresh protected dispatch in the same production lane after an eligible
attendance release attempt. The recovery workflow authenticates the terminal,
first-attempt origin, its stop intent and reviewed plan, and the exact serving
predecessor and ownership epoch before using the database classification.
Forward attendance releases remain held pending qualification of the recovery
pair.

The production caller passes the required recovery secret names to both
reusable workflows. The existing protected Environments supply the values
to the provider and migration steps that use them.

- **Confirmed PRE.** The protected job checks both migration ledgers, schema
  and grants under the migration locks. Exact original PRE permits one
  takeover of the pinned predecessor from the proved stopped epoch, followed
  by stable readiness.
- **Confirmed retained baseline.** An authenticated, locked readback of the origin
  plan's 0475 timestamp, ledgers, schema and grants permits restart after a lost inverse receipt.
- **Confirmed POST.** The protected job checks the exact expanded state under
  the same locks and requires evidence that the original apply step ran.
  Keep the writer fenced until the protected inverse succeeds and its result
  is authenticated. Then the recovery workflow can take over with the pinned
  predecessor and verify stable readiness.
- **Ambiguous.** Mixed ledgers, mismatched serving identity, unproved stop,
  an uncertain inverse, or missing or mismatched required evidence stop
  recovery.
  Keep the fence and escalate to the release operator.

In either takeover path, a lost reply can be confirmed only by readback of the
exact active predecessor at the next epoch under the expected actor. A pending
or foreign owner leaves the handoff open without another takeover.

### Missing forward receipt after apply

Once the protected attendance release ships, a forward transaction can commit
even if its receipt upload fails or the artifact is lost before takeover.
Without the receipt, candidate takeover and same-run recovery refuse and the
writer stays fenced. Establish the outcome through protected classification.
Even a successful apply step cannot substitute for the original
`production-release-forward-<run_id>-1` artifact.
The verifier requires the unique, successful apply job at the same workflow
SHA and run attempt 1, with both the transaction and upload steps successful.
It matches the unexpired artifact by name and ID, checks its repository, run,
branch and head SHA, and verifies the downloaded ZIP's size (at most 16 KiB),
SHA-256 and single expected JSON file. The receipt binds the original plan run
and archive, candidate SHA, release reference, target fingerprint, stopped
epoch, expanded and restored ledger digests, and 0475 timestamp digest. A log,
saved copy or hand-built receipt is audit evidence only.

The release operator can reconcile an eligible attempt under the production
release gate above. With automatic promotion disabled, start a fresh protected
`deploy-production` dispatch on `main` in the same production lane. Set
`release_recovery_run_id` to the original run ID and leave all other inputs at
their defaults. Both runs must be attempt 1. The origin must be a
completed protected dispatch on `main` that failed or was cancelled, at the
same workflow SHA or an ancestor of the recovery workflow SHA. Its workflow
must have retained the stop intent before STOP.

Recovery authenticates `production-release-stop-intent-<origin_run_id>-1`
from the original prepare job using the same archive checks. It verifies
that preflight and intent upload succeeded before STOP and that the original
plan archive and target fingerprint match. The POST path requires the exact
pinned predecessor Worker and completed container image rollout serving at
100%, with the original actor fenced and stopped at preflight epoch plus one.
The workflow classifies both ledgers, schema and grants under lock. If it
confirms original PRE, follow the PRE path above. For POST, the original apply
step must have reached a terminal conclusion of success, failure or
cancellation. Restart after POST requires an authenticated inverse bound to
that classification.

For [release attempt 46099587335](https://github.com/TogetherWeOwn/two-bot-next/actions/runs/46099587335),
the interrupted workflow also accepts the reviewed candidate Worker and
completed image under the original stopped epoch. It authenticates the
successful forward artifact and requires the locked POST classification to
match its 0475 timestamp digest before running the inverse. The workflow
then restores the retained pair and verifies stable readiness before handoff.
While the writer is fenced, the image check accepts a fully applied rollout
and matching application configuration with zero running instances.
The restored bot starts only after the protected takeover.

Keep the release held and escalate to the release operator if the workflow
is unavailable, the serving pair or stopped epoch has drifted, or any required
evidence is missing, expired or mismatched. For this path, that evidence includes
the original stop intent and plan, the recovery admission and classification,
and the inverse result for POST. Preserve the fence and the run's evidence.
Leave any uncertain restart to the exact readback described above.

### Offline recovery report

Use Python 3.11 or later to run `scripts/production_recovery_report.py` on saved
`production-release-restored.json` receipts against one independent,
bracketed `production-ownership-status` observation. Use the latest verified
observation from the protected status path. For each receipt, preserve its
original producer and authenticated archive provenance, and record the
SHA-256 of the extracted JSON bytes at verification. Supply that recorded
digest with the saved JSON file.

```sh
python3 scripts/production_recovery_report.py --status ownership-status.json \
  --receipt "$prior_receipt_sha256" prior-restored.json \
  --receipt "$current_receipt_sha256" current-restored.json
```

`current_as_of_observation` requires a later observation of the same Worker,
deployment, image, rollout, and running owner at the receipt's active epoch.
A greater ownership epoch for the same application and namespace gives
`superseded`, including when a second fence still holds the writer. A receipt
with missing, mismatched, or unreadable evidence gives `unverified` and leaves
the other rows available. The timestamp limits the report to the supplied
observation. Use the protected workflow for recovery decisions and keep the
original receipts for audit. Exit 0 means the report was generated. Exit 2
means the report could not be generated.

## Attendance predecessor identity at both PRE endpoints

Use the same Worker and container identity check at both database endpoints.
Derive the endpoints from the authenticated forward plan using `ledger_endpoints`
at the pinned release revision.
[Protected release source](https://github.com/TogetherWeOwn/two-bot-next/blob/46bd2f2bd50edd5c9ad73f1f8174e6f923ce1650/scripts/production_release_forward.py#L13).

| Endpoint | Cutover | Store | Schema marker |
| --- | --- | --- | --- |
| Before apply | 115 rows through `0473` | 20 rows through `0465` | `attendance_recovered_at` absent. |
| After guarded inverse | 116 rows through `0475` | 20 rows through `0465` | `attendance_recovered_at` and the original `0475` ledger timestamp retained. |

For a retained baseline, the plan and forward receipt bind the same `0475` timestamp digest.
Use the separate
[planner receipt checks](https://github.com/TogetherWeOwn/two-bot-next/pull/2478)
for the full ledgers and retained timestamp.

### Check the shared rollback SHA

Dispatch `build-predecessor` from protected main to build the reviewed export.
It emits the Worker modules, OCI image and their recorded identities. This
receipt covers packaging. Staging qualification at either PRE endpoint requires
a compatible isolated target that stops the exact runtime when its use window expires.
Keep rehearsal admission pending until the protected workflow caller and
provider adapter are available. For an existing reservation with a startup
refusal or unresolved cleanup, follow the staging release operator's
[startup refusal handoff](staging-rollout-gate.md#startup-refusal-handoff),
including when protected stop is unavailable.

Before handing the bundle to a staging caller, use
[`verify_predecessor_bundle`](../scripts/predecessor_bundle.py) with the reviewed
workflow SHA, run ID, artifact ID and ZIP digest, the authenticated GitHub run
and artifact records, and the same private ZIP the caller would use. The
offline check binds the full Worker file inventory and OCI image stamps to
the first successful producer attempt. It also verifies that every layer named
in the selected OCI manifest is present at its declared size and SHA-256 digest.
Staging still needs the serving proof below.

1. For the reviewed rollback predecessor, record its Worker source SHA and
   module digests, container image digest and expected runtime
   `build_revision`, `build_id` and `deploy_id`. The forward candidate has
   its own source SHA and image digest. Pin the reviewed predecessor inputs
   and keep its Worker UUID pending until observed.
   [Same-source build inputs](https://github.com/TogetherWeOwn/two-bot-next/pull/2479).
2. For staged proof at each endpoint, match the protected artifact and
   endpoint receipt to those pins. Record the actual staged Worker UUID and
   annotation beside the observed image digest and runtime stamps. Use the
   [promotion evidence contract](#build-identity-and-the-readyz-gate) for
   artifact validation. The
   [prior staging certificate](https://github.com/TogetherWeOwn/two-bot-next/actions/runs/45464932482/artifacts/14955502728)
   and [restored inventory](https://github.com/TogetherWeOwn/two-bot-next/actions/runs/45471105110/artifacts/14956218306)
   demonstrate that identity comparison on the expanded schema.
3. For authenticated serving readback, match the protected provider evidence
   to the endpoint. Before apply, preflight verifies the exact serving pair,
   its supported ownership protocol and the original plan. After inverse,
   match the authenticated inverse to the restored pair and stable-readiness result.
   Record the production Worker UUID separately from the staged UUID.
   Preflight records pins and an epoch. The recovery result records the
   provider state and stable poll count. Use a separate authenticated runtime
   observation of the same Worker and image for the actual runtime stamps.
   Keep the runtime identity pending when that observation is missing.

`production_ownership_status.provider_sample` reads `workers/message` on the
exact 100%-serving Worker version. Release preflight and interrupted recovery
require that annotation to equal `rollback_sha`. Recovery also uses
`rollback_sha` as the expected stamped runtime `build_revision` for
`Rollback.wait_stable`, which checks the Worker version header and gateway
readiness. The older pre-stamp readiness path can pass with unknown stamps.
Require observed stamps when claiming a stamped runtime identity.

When the Worker backport is annotated with its own revision and the retained
image is stamped with an earlier one, the earlier SHA fails the Worker
identity check and the later SHA fails readiness. Record the two actual
revisions and the image digest as a release integration dependency and keep
qualification pending at both endpoints. Preserve truthful source stamps.

The [registry disposition helper](../scripts/pre_registry_cleanup.py) is an
offline contract exercised by synthetic fixtures. Keep live registry cleanup
pending until a protected workflow collects and verifies the evidence below.

For an interrupted or expired isolated rehearsal, the protected workflow must
record the planned immutable registry reference with the reservation before the
copy starts. After publication has settled and the exact staging target passes
cleanup readback, it must authenticate a fresh lookup of that reference.
`already_absent` records confirmed absence in that repository. A present digest
yields `unresolved_digest_reference` and leaves registry cleanup open. The
publication plan creates no reservation tag, and the documented Cloudflare image
removal can affect rollback images. Preserve shared or retained content and keep
the existing protected cleanup approval in force. [Cloudflare image management](https://developers.cloudflare.com/containers/guides/image-management/#registry-limits)

Hosted source-level CI runs the
[synthetic refusal case](../scripts/ci/test_predecessor_serving_identity.py)
for both choices of `rollback_sha`.

### Prepare the predecessor image for isolated staging

Open [`materialize_predecessor_bundle`](../scripts/materialize_predecessor.py)
with the same private verified ZIP and its reviewed pins. Within that context,
call [`plan_predecessor_image`](../scripts/predecessor_image.py) with the
protected caller's authorized staging repository. Use a dedicated repository
named `two-bot-next-attendance-predecessor-staging` in that registry namespace.
The plan checks the local image archive hash and the stamped manifest digest
against the build receipt. Keep the materialization private and stable until
the copy completes.

The planned argv uses `skopeo copy --preserve-digests --dest-tls-verify=true oci-archive:<archive>
docker://<repository>@<manifest-digest>`. Skopeo 1.20.0 selects the single
unnamed image from the OCI archive and uploads its manifest at the digest
reference. The OCI layout index locates that image. The protected publisher
needs an approved Skopeo build and registry access with blob upload, digest
manifest PUT and digest GET for the dedicated repository. The staging runtime
also needs pull access to the digest in that repository. Bind Skopeo to the
protected adapter's private auth file with `--dest-authfile` or `REGISTRY_AUTH_FILE`.
[Skopeo copy](https://github.com/containers/skopeo/blob/v1.20.0/docs/skopeo-copy.1.md) ·
[OCI Distribution manifest PUT](https://github.com/opencontainers/distribution-spec/blob/v1.1.1/spec.md#pushing-manifests)

After copy success, the protected adapter must make a fresh authenticated
`GET /v2/<namespace>/<repository>/manifests/<manifest-digest>` with
`Accept: application/vnd.oci.image.manifest.v1+json` on the planned registry.
Require HTTP 200 from the exact request scope without redirects. Supply the
effective digest reference, the `Content-Type` media type without parameters,
and the original response bytes with a 1 MiB cap plus one overflow byte. Set
descriptor size to the observed byte count. Only set the descriptor's `digest`
when the registry sends `Docker-Content-Digest`. `verify_registry_manifest`
requires the exact scope and OCI manifest media type, and hashes the response
bytes against the producer's `image_manifest_digest` from `build.json`. Any
reported digest must also match before it returns `<repository>@<manifest-digest>`.
Keep admission pending until the protected publisher proves registry authority,
digest readback and runtime access. This source change supplies an offline
contract and synthetic evidence.

## Regression gate against production

Before any production mutation, every ordinary promotion compares the
soaked candidate on staging with production as it serves now:

- The `soak` job acquires and readies the guarded SHA in its finite window,
  then records a soak-baseline `/ops/metrics` scrape
  (`wrangler/scripts/rest-5xx-counters.mjs`, same `staging` Environment
  bearer). Automatic runs and manual staged takeovers measure the full fresh
  interval with `wrangler/scripts/staging-soak-window.mjs`; a manual
  cutover-hold deploy retains its distinct no-delay policy.
- Under that same workflow's staging lock, it runs the final staging user-flow
  probe pinned to the guarded SHA and bound to
  the guarded run-attempt build (a same-SHA redeploy no longer proves the
  candidate soaked), one `/ops/metrics` scrape, and a read-only listing of
  the main-branch `deploy-staging` runs. If staging now serves another
  build, an automatic run skips green when a staging run still promotes
  that build (`staging-superseded`: that build promotes itself) and refuses
  when nothing promotes it (the promotion stalled: the serving build has no
  newer green or in-flight staging run behind it); a manual run refuses. The
  scrape receipts carry the process identity
  (`two_bot_process_incarnation`): when the identity changed between the
  baseline and the post-soak sample, the process restarted mid-soak and the
  cumulative counters after the restart no longer cover the soak, so the
  ratio records `insufficient_data` instead of a pass. The baseline is always
  supplied by artifact ID from this run and attempt, never historical evidence.
  A post-sample original-grant readiness check and confirmed release must
  succeed before the job can pass; unknown cleanup is not a green verdict.
- `staging-soak-evidence` only forwards that successful job's recorded
  verdict. It has no staging secret, live probe or lifecycle authority and
  cannot turn a failed/cancelled soak or release into qualification.
- The `production` job then runs the passive production probe and the same
  scrape against production as the baseline (production's counters since its
  process started, normally a day or more of traffic), and
  `scripts/promotion_regression_gate.py compare` refuses when a journey
  (`health`, `readyz`, `build`) passes on production but failed on staging,
  or when staging's REST 5xx ratio exceeds max(1.5 × production's ratio, 5%)
  with at least 3 staging 5xx responses. A valid same-process counter delta
  with fewer than 10 requests still refuses as `rest_5xx_regression` when it
  meets that regression threshold; otherwise it refuses as `insufficient_data`.
  Missing baseline or identity cannot produce a pass. A production baseline
  below 10 requests falls back to the 5% floor.

A failing production journey lowers the baseline, never the bar: the gate
only asks that the candidate is no worse than what serves now. The
`transport` result stays out of the 5xx count, as in `rest_5xx_rate`. Rollback
and the live-SHA redeploy skip both legs.

## Post-deploy watch

The in-run gates judge a few minutes. After an ordinary takeover promotion
passes them, the last steps of the `production` job keep watching production
for 30 minutes (`scripts/post_deploy_watch.py`):

- every 10 s: `/health` 200 and `/readyz` 200 with gateway ready and the
  promoted build revision. 18 consecutive misses (~3 min, the deploy gate's
  stability window) is a breach; a single blip is not;
- back-to-back REST 5xx windows through the same
  `promotion-error-gate.mjs` verdict as the deploy gate. The last window
  starts late with a shorter sample and may finish up to 2 minutes past the
  deadline, so the final minutes are judged too. A failing window is a
  breach; two unscrapeable windows in a row are a breach; a quiet window
  never is. A missing bearer records one `skip` window and starts no more:
  the token cannot appear mid-run, so respawning a window every poll only
  wastes processes;
- until success, each healthy poll and the closing sample check authenticated
  `/ops/metrics` at `two-bot-next-production.5150.workers.dev`. A scrape must
  carry the admitted deploy ID. A failure recorded before confirmation is a
  breach. Counters reset on restart. Success requires a positive count and a
  completion time after the ownership cut began, recorded in `watch.json`.
  Intentional publication skips count as successful attempts. Clock skew may
  delay confirmation. Missing or stale evidence fails at close, including when
  there is no bearer. The SHA guard refuses staged takeovers without stamped metrics;
- every minute, and again before closing the watch or reporting a breach:
  the promoted Worker version still serves 100%. If an operator rollback, a manual
  Cloudflare change, or a traffic split moved traffic, the watch stops
  without touching anything.

On a breach the job restores the pre-deploy snapshot (Worker version AND
container image, with takeover) through the same reviewed
`worker_container_rollback.py` as the in-run auto-rollback, and the run fails
red. An unreadable Cloudflare version or unverified mirror result produces a
watch error. Protected releases use their existing recovery workflow when
the production job fails.
Because the watch runs inside the `production` job, the `deploy-production`
lane stays held from the deploy to the end of the watch: no newer deploy
lands mid-watch. An
operator who needs the lane sooner cancels the run. The GitHub Deployment
record is written before the watch; a watch rollback shows in the run
summary and its evidence artifact. As after a manual rollback, set
`PRODUCTION_AUTO_PROMOTE_HOLD_UNTIL` after a watch rollback, or the next
automatic run re-promotes the same build.
## Deploy notifications

The final step of the `production` job reports every production change to
the release-verification webhook, which opens a verification card for the
release manager and feeds the release log. One HMAC-SHA256-signed JSON
record per run (`scripts/deploy_notify.py`):

| Field | Value |
| --- | --- |
| `event` | `deploy`, or `rollback` for an operator rollback dispatch |
| `outcome` | `success`, `rolled_back` (a gate failed, or the post-deploy watch breached, and the snapshot was restored) or `failed` |
| `sha`, `versionId`, `imageDigest`, `previousVersionId` | the guarded SHA, the new (or restored) Worker version, the promoted image digest, the snapshot's previous version |
| `runUrl`, `startedAt`, `finishedAt` | this run |
| `reason` | for a rollback, failure, or live-SHA recovery: which gate failed, whether a failed restore was also rolled back, or the recovery mode |

Bindings: repository variable `PAPERCLIP_DEPLOY_WEBHOOK_URL` (https) and
secret `PAPERCLIP_DEPLOY_WEBHOOK_SECRET`. Headers `X-Paperclip-Timestamp` and
`X-Paperclip-Signature: sha256=<HMAC(secret, "<timestamp>." + body)>`; the
receiver allows 300 s of clock skew. The step is never a gate: it runs with
`continue-on-error`, a 2-minute timeout, and only a notice when the bindings
are unset. The daily release audit cross-checks GitHub runs, so a lost
delivery is still caught. Values outside their allowlisted shapes are sent as
`null`; the step never prints the secret, the signature or the response.

## Production error-rate gate

The `production` job ends with the same REST 5xx promotion gate staging
runs (`wrangler/scripts/promotion-error-gate.mjs`, `--user-agent
two-bot-next-production-rollout/1.0`): it scrapes live production
`/ops/metrics` and fails the stage on a `rest_5xx_rate` firing, so the
auto-rollback below restores the pre-deploy snapshot (Worker version AND
container image). Live enforcement needs the `PRODUCTION_METRICS_SCRAPE_TOKEN`
secret (a `production` environment secret, 32+ chars); without it the step
records a skip, never a pass. The gate does not run in rollback mode (after
a restore there is nothing to roll back to). **Failure injection never runs
against production**: the production workflow has no drill/fault input, guard
binding or rehearsal flag. The workflow-policy suite pins the exact six
production inputs and greps for the retired switch so it cannot return, even
as an unarmed default. Recovery proofs run on staging only (see below).
On 10-20 20:54Z a forced production drill deployed, failed the ownership read,
and its auto-rollback refused on image provenance, leaving production degraded
until the next automatic deploy. Never repeat that drill on production.

## Build identity and the `/readyz` gate

Ordinary promotion does **not** rebuild a SHA. Staging bundles the Worker once,
serves those saved modules with `--no-bundle`, and builds the stamped container
once. After deploy/readiness, voice synthetic and the pinned-history guard all
pass, `certify-promotion` uploads `bot-promotion-<run id>-<attempt>`. Fault drills,
rollback proofs and an opted-out voice gate never certify. The diagnostic
`staging-rollout-evidence` upload stays independent and still runs on failure.
Packaging unsets `WRANGLER_OUTPUT_FILE_PATH`: Wrangler's dry run writes session
and deploy records too, and must not contaminate the real deploy's single receipt.
Neither **Re-run all jobs** nor **Re-run failed jobs** can certify: the
deploy-called voice and help synthetics refuse every rerun, and a partial rerun
can also reuse earlier deploy evidence. Subject to existing holds and
authorization, follow the
[staging qualification and recovery procedure](staging-rollout-gate.md#full-window-workflow-and-recovery-semantics)
for the intended exact `main` SHA. A reviewed run certifies its serving SHA.
Verify its workflow SHA separately. Wait for all qualifying jobs and release, and retain the fresh
receipts.

The certificate contains only a closed version-1 receipt and `modules/`: source
repository/SHA/run/attempt, original compiled stamps, verified staging Worker and
rollout identities, image digest, compatibility settings and each module's path,
size and SHA-256. No generated environment config, sessions, diagnostics or
secrets enter it. Intake refuses duplicate JSON keys, unsafe paths/symlinks,
unknown fields/types and extra/missing or mismatched modules. Limits: 64 KiB
receipt, 32 modules, 8 MiB per member and 16 MiB expanded module bytes.

Production independently verifies the current successful main staging run and
attempt, exact workflow/repository and immutable artifact ID/archive digest. It
rechecks the source attempt immediately before copying. Missing, expired,
ambiguous or incompatible artifacts fail **before any production mutation**;
there is no rebuild fallback. Docker pulls/tags/pushes the admitted digest into
the existing production image repository using Wrangler's normal short-lived
registry login, then verifies both RepoDigests and the remote manifest digest.
A changed digest or foreign account/repository publishes no admission. Rollback
image provenance remains production-local; staging image references are not
accepted as production rollback receipts.

`production_deploy.py render --artifact` combines the admitted modules and
production-local digest with the checked-out **production** TOML/bindings only.
It removes image build inputs, disables rebundling and refuses compatibility
drift. Production has its own Worker UUID and Deployment event ID, while the
binary keeps the exact original staging `build_revision`, `build_id` and
`deploy_id`. The readiness gate judges those admitted stamps plus the new exact
serving Worker headers. Before the stable readiness window, a GET-only identity
preflight checks the intended production Worker, application image and target
rollout without demanding running instances: takeover stops the process, and the
first owned `/health` probe starts it. After the window, a separate GET-only proof
requires image convergence and live exact-version `/health` plus original-stamp
`/readyz`. The two supported completed Durable Object counter shapes (active/healthy
0/1 or 1/0) need two consecutive fully passing observations, finished rollout steps
and all instances updated; any miss resets confirmations. Empty rollout listings
or the exact older rollout identified by the pre-deploy snapshot may poll; a newer
foreign-image rollout refuses. If the 600-second window expires without any
accepted observation, the refusal names the last wait class in fixed vocabulary —
`awaiting_rollout_listing`, `awaiting_application_config` or
`awaiting_runtime_convergence` — so the next run can tell a stalled control-plane
rollout from an application-config lag. A different same-SHA build still refuses.
The production event ID is not restamped into the image.

Live-SHA recovery uses the verified main CI runtime archive for the guarded
SHA and stamps this run's `build_id` and `deploy_id` in the image. Recovery
builds from source through `image_vars` if the SHA predates the archive
producer or the verified attempt's archive is missing or expired. Any other
archive verification failure stops recovery. If a partial rerun omitted
`container smoke`, rerun all jobs on the same main push before dispatching.
Rollback uses its existing production snapshot and digest.

Production renders its own config instead of calling `staging_rollout.py
prepare`. That path also snapshots the staging Cloudflare application and
checks the staging ownership receipt, which production does not use. Ownership
takeover runs as the P2–P4 steps in
[Production ownership takeover](#production-ownership-takeover-p2p4) below.
`scripts/production_deploy.py
render` reads the checked-in `wrangler/wrangler.toml`. With `--artifact` it
verifies the saved module inventory and renders immutable inputs as described
above. The legacy recovery invocation makes source/build paths absolute and
sets `image_vars` on the single production container; existing protected tests
still pin that legacy diff. The lockfile's Wrangler
(4.168.0) runs the deploy: `wrangler-action` uses the installed version when
`wranglerVersion` is omitted, and the job runs `npm ci` first.

The gate polls `/readyz` every 10 seconds for up to 30 attempts. In ordinary
deploy mode the expected build/deploy IDs are the original admitted staging
stamps, not the new production event's IDs. For live-SHA recovery only, it passes
an answer when its JSON `build_revision` equals the guarded SHA, its `build_id`
equals this run's `<run id>-<run attempt>`, **and** its `deploy_id` equals this
run's deploy ID: the build ID and deploy ID prove the intended container serves,
not a previous build of the same SHA still draining. Rollback mode checks the revision
only, because the serving version was built by an older run.
The `/readyz` field `statbot_capture_active` requires a ready gateway and both
configured capture writers to have committed a batch in this process and lost none
since. Each writer commits an empty batch at startup, so a quiet guild is active
without member traffic once the database accepts writes. A drained or aborted
writer, a queue overflow, a closed queue or a failed write makes it inactive
until the next restart.

| `/readyz` answer | Result |
|---|---|
| 200 with gateway `ready`, revision is the SHA, `build_id` and `deploy_id` match the admitted artifact (ordinary deploy), this run (live-SHA recovery), or any stamped values (rollback), held for 18 consecutive polls (~3 min) | Pass: gateway ready and stable |
| 503 with the SHA and passing build/deploy ids (same rule) | Keep polling, then fail (auto-rollback only after a takeover; see below): a parked gateway never certifies a build |
| 200 with gateway `starting` or `down` | Keep polling, then fail (auto-rollback only after a takeover; see below) |
| 503 `{"error":"ownership_fenced"}` with no build fields | Keep polling; fail at the end. The fence releases at cutover step 3.5, so the identity match is established only after the takeover |
| Revision is the SHA but `build_id` or `deploy_id` differs from the precisely admitted artifact (or this recovery run) | Keep polling; fail at the end: the previous container still serves this SHA |
| `build_revision` is another SHA | Keep polling; fail at the end |
| `build_revision` and `build_id` are both `unknown` (not stamped) | Deploy: keep polling; fail at the end. Rollback: recorded as a pre-stamp version, not a failure, but only on 200 with gateway `ready`; otherwise keep polling, then fail |
| `build_revision` is `unknown` and `build_id` is not | Keep polling; fail at the end |
| `build_revision` or `build_id` is missing or not a string, `deploy_id` is missing in deploy mode, or the body is not a JSON object | Keep polling; fail at the end |
| Body exceeds 65,536 bytes, JSON repeats an object key, nests past the depth bound, or `build_revision`/`build_id`/`deploy_id` has an unexpected shape | Keep polling; fail at the end with a fixed single-line reason that echoes no remote value |
| Any other status, including `000` (no answer) | Keep polling; fail at the end |

A single 503 (gateway `starting`) poll never passes the gate — the 10-15
deploy passed on one such poll ~10 s after rollout while already
crash-looping (see the detection gap in
[production-incident-2026-10-15-postmortem.md](production-incident-2026-10-15-postmortem.md)).
Green requires the follow-up ready observation in the first table row: the
200-ready answer held for 18 consecutive polls (~3 min). A nonpassing answer
resets the stability streak, but the gate keeps polling and can still pass on
a later 18-consecutive-poll 200-ready window within the 60-poll stability
budget (~10 min); if no such window completes, the gate fails. After a takeover, a failed gate rolls back
automatically when the deploy and pre-deploy snapshot succeeded; without a
takeover or snapshot the run just fails (see below).

A failed gate after a takeover rolls back automatically
(`scripts/worker_container_rollback.py`): the `production` job's `snapshot`
step records the serving state **before** `deploy`. Its `auto_rollback` step
runs on `failure()` only when deploy mode, takeover, successful deploy and
successful snapshot all hold. It restores that local receipt's Worker version
AND container image with takeover, requires the stable gate on the restored
build and uploads `production-auto-rollback-evidence`. This is in-job recovery:
**no dispatch, new job or reviewer is needed**. The original gate has no
`continue-on-error`, so the run stays red after a successful restore. The
rollback restores service; it never certifies the failed build. The workflow
policy pins this ordering, condition, local snapshot command and red outcome.
Without a takeover or a successful deploy/snapshot the run fails for the
operator; a failed restore is never a reason to wait for the next deployment.

### Protected attendance release

Both protected dispatches refuse until activation. The caller binds the
approved plan and staged artifact to the exact stopped writer and retains the
runner artifact for 14 days. Standalone apply refuses attendance expansion.
After activation, use an attempt-one protected main dispatch. Keep the writer
fenced until classification and any required inverse are authenticated.
Preserve the original attempt and evidence. [Recovery guide](#recovery-after-the-protected-workflow-ships)

After the production rollback script posts a Worker restore once,
it checks the current deployment immediately. A valid but nonmatching serving
version allows up to six more readbacks, ten seconds apart. The target must serve
100% of traffic before the image restore proceeds. Exhaustion fails with
`rollback_not_active`; a readback error or split traffic still stops the restore.
The confirmation never posts again.

<a id="daily-staging-proof"></a>
### On-demand staging proof

Dispatch `staging-rollback-drill.yml` on `main` with `target_version` empty
and `sha` set to the full 40-character lowercase candidate commit.

1. Dispatches only `deploy-staging.yml` on `main`, with the existing staging
   error-rate gate rehearsal and explicit prior-SHA opt-in. No production dispatch
   or traffic fault is involved. The GitHub REST `2026-03-10` dispatch response provides the exact
   child run ID; a missing ID refuses without redispatch or guessing "latest".
2. Waits up to 70 minutes for that run, including queue time. The initial
   lookup of the exact child run can retry twice on HTTP 404, 500, 502, 503
   or 504, with delays of 5 and 10 seconds. Every later read (polling, jobs,
   artifacts) repeats twice, with the same delays, on HTTP 500, 502, 503, 504
   or a request that got no HTTP answer, then fails `github_request_transient_failure`
   (`github_transport_failure` when the wrapper's own pipe or 45-second limit trips); other
   statuses fail `github_request_failed_no_retry` at once. The dispatch is
   never repeated. The child's admission step refuses a queued proof only when `main`
   advanced past the workflow head with a change outside `crates/` and `docs/`
   (`Staging dispatch superseded by main`): queue time behind a normal staging
   deploy alone does not fail it. A timeout does
   not cancel the child: inspect the exact `child_run_id` in the wrapper log
   and its staging outcome without redispatching. The snapshot, deploy and
   rollout readiness steps must pass, the injected error-rate gate must fail,
   and the in-job auto-rollback and evidence upload must succeed. The child
   **must remain red**; a green child does not prove recovery.
3. Checks `staging-rollout-evidence`: the restore must name the exact pre-deploy
   Worker version and image digest, with takeover and the stable 200/gateway-ready
   gate. The deployed `child_sha` must equal the requested SHA. The
   `workflow_sha` can differ.
4. Requires a green `staging-use-release` job and ordered finish, status and stop
   receipts in `staging-use-deploy-stop-<run>-1` for the same window and attempt.
   Status and release must agree on the restored build; `not-owned` is not a stop.
   The wrapper passes only after validation and artifact upload.
5. Uploads the sanitized `staging-rollback-proof` artifact (`proof.json`) on
   success or failure, retained for 14 days. A passing receipt records the
   child run ID/SHA and restored members. A failed receipt records a fixed
   error code and the child run ID when dispatch returned one. The wrapper
   remains red, and a failed receipt does not confirm recovery or shutdown.
   A refused rerun uploads `staging-rollback-proof-attempt-<attempt>` so the
   first attempt's artifact stays available under its original name.

The child is named `staging rollback proof`, not a staging certification run.
Production excludes it from latest-certification history only after re-reading
its same-repository main dispatch, exact first attempt, and all six expected
step outcomes above. A name alone, a failed/missing restore, or a running proof
never excuses a red staging run; a proof never certifies a commit for promotion.

The child honors `STAGING_SOAK_HOLD_UNTIL` before the schema gates or deploy:
an armed/invalid hold fails the proof without changing the observed staging
build. Inspect the hold and resume the proof after the observation window;
do not clear a hold to make a proof green. Explicit arm/disarm dispatches without
the error-rate switch retain their exception.

The wrapper runs outside `staging-lifecycle` so its child can acquire that lane.
At workflow admission, proofs and Worker-only drills still share a separate
single-pending-slot queue: a new dispatch can replace a waiter there. The
Worker-only drill gets the preserving queue only when its job reaches
`staging-lifecycle`. Its separate evidence does not count as automatic proof.

Failures open or update the `staging-rollback-proof` incident; verify the exact
wrapper, child and artifact before closing it. No scheduled watcher or dry run
qualifies a proof. Wrapper reruns fail without dispatching: inspect the original
child run and staging state before recovery.

Both gate curls enforce `--max-filesize 65536` (64 KiB). Any transfer
failure counts as `000`, even if curl reports HTTP 200 and leaves a valid
JSON prefix. The readiness judge independently reads at most 65,537 bytes
and refuses over-cap evidence with `/readyz answered over the body cap`
before UTF-8 decoding or JSON parsing; exact-cap valid evidence is still
graded normally. This byte limit matches the staging probe's body cap.

Remote identity shapes are validated before any value enters diagnostics:
only `unknown`, a 40-character hex revision, a bounded digits-digits
build ID, or a canonical deploy ID can appear in output. Newline, pipe, control, overlong and
secret-shaped values yield the fixed unexpected-shape refusal above. The
raw `/health` and `/readyz` bodies reach the log only through
`production_deploy.py excerpt`, which prints the first 2048 body bytes as
one escaped line (escaping can make that line longer), so a hostile answer
cannot forge log or summary lines.

Polling matters because a replaced container can keep answering with the
previous revision — or, on a same-SHA redeploy, the previous build — for a
while. The gate sends an explicit agent,
`two-bot-next-production-rollout/1.0`, the production twin of the staging
gate's agent. The staging gate sets one because the edge rejects Python's
default agent. The run summary records the status, the state and the
`build_id`, so the watch log can tie an answer to one run.

In rollback mode the same gate reads the revision that the rolled-back version
reports, so `sha` must be that version's commit. A version built before this
change reports `unknown` for both fields. The gate records that as a pre-stamp
version and does not fail the rollback. Any other revision fails it.

### Deploy IDs, `/version` and Deployment records

Every staging and production deploy carries a deploy ID `YYYY.MM.DD.N+sha7`:
the UTC calendar date, N = the Nth deploy of that environment that day
(starting at 1), and the 7-character short SHA of the deployed commit. The
compute step derives N inside the deploy lane as one plus the count of that
environment's recorded deploy IDs created on that UTC date
(`scripts/deploy_id.py next`): only Deployment rows whose description is a
deploy ID count, since Actions auto-creates `environment:` rows (each deploy
job's own run included) that carry none. The lanes serialize deploys, so the
count cannot race. A malformed ID, or an ID naming another commit, refuses
before anything is rendered or snapshotted.

The staging deployment ID is stamped into the image as `BOT_DEPLOY_ID` next to the
revision and build ID, compiled into the binary, and reported on `/readyz` as `deploy_id`
(which the gates judge) and on the always-200 `/version` endpoint as
`{"deploy_id", "sha", "build_id"}` (which judges nothing, so deploy records
can read what serves without judging readiness). Ordinary production promotion
retains that original stamp: its newly computed production event ID appears in
the GitHub Deployment record, not in the unchanged binary. Live-SHA recovery
builds/stamps its own ID. The Worker proxies `/version` like `/readyz`.
A build from before stamping reports `unknown`;
rollback mode ignores the reported ID because the restored build carries its
original stamped ID. Deploy mode likewise judges the legacy
revision/build-ID shape for a guarded SHA whose Dockerfile predates the
`BOT_DEPLOY_ID` ARG, since that binary can never report a deploy ID.

After the gates judge, the record step stores the deploy as a GitHub
Deployment with `environment` set to `staging` or `production`, the deploy
ID as its description and in its payload, and posts its `success`/`failure`
status with links to the run and the Worker. A rollback mints a fresh event ID
and names itself in the payload, since its event ID differs from the restored
build's stamped ID.
The record step runs after the auto-rollback, so a record failure fails the
run red with the service already restored: bookkeeping never gates
recovery. `scripts/ci/test_workflows.py` pins the compute/record step
shapes and their order against the stamp, gate and rollback steps.

Production deploy records and the immutable `production-promotion-evidence`
artifact include `gateway_startup` from the first `/readyz` response that
passes the deployment's identity and readiness checks. `started_unix` is when
the bot enters its serving startup path. `ready_unix` is when the process
first observes a Discord `READY` (`fresh_identify`) or `RESUMED` (`resume`)
dispatch. `gap_seconds` is their difference at whole-second precision.
The process keeps that first sample through later reconnects. An older build
or an unavailable sample records `null`. Rollback records omit the field.

## Production ownership takeover (P2–P4)

Implements P2–P4 of the approved design
([cutover-production-takeover-design.md](cutover-production-takeover-design.md)).
Staging keeps its own client and behavior; nothing here renames, repoints, or
relaxes the staging gate. This step never activates production: GO stays the
cutover lead's separate decision on the B4 execution card
([cutover-sequence.md](cutover-sequence.md) §§4–5).

**Requesting it.** A deploy ALWAYS takes over, manual or automatic: a
manual deploy can never leave production fenced (10-20 13:31Z: a manual
dispatch without `takeover: true` served 503 `ownership_fenced`/`not_owner`
for 23 minutes). `takeover` now defaults to `true`, and `takeover: false` no
longer skips a deploy's takeover (the guard prints a notice). The only way to
deploy without the takeover is the explicit B4 cutover hold,
`cutover_hold: true` (deploy mode only, default `false`): the guard records
`Takeover: SKIPPED by cutover_hold: the ownership fence STAYS HELD` in the
run summary, the job deploys and stops, fenced answers carry no build
fields, and the gate fails without being a rollback signal. In rollback mode
`takeover` still selects the post-restore ownership read and confirmation.

**Order inside the `production` job** (same Environment approval as the deploy):

1. `Require production ownership-control configuration`: `preflight` through
   `wrangler/scripts/production-ownership-control.mjs` before anything is
   replaced. It refuses a missing/short control token or a non-production
   origin before the deploy.
2. Deploy (or rollback) runs as before. `Record the Worker version and SHA`
   exports the single Worker version serving 100% as `NEW_VERSION`, and
   refuses the takeover when traffic is split or unreadable.
3. P2 `Read production ownership state without starting`: authenticated GET
   against the production Worker URL. It confirms the serving deployment is
   the recorded `NEW_VERSION` with `running=false`. For about 330 s (34 reads,
   10 s apart) it waits out the version change: a `503 deployment_mismatch` or
   an answer still naming the previous version is read again, because the
   ownership Durable Object keeps running the previous code until
   Cloudflare's deferred update reaches it (up to about 300 s, observed on
   2026-10-10 after both a deploy and a secret change). A mismatch that outlasts the window, and every other refusal or a
   running container, is NO-GO and the run stops before any POST. The validated,
   supported-field response is tee'd to the run log as the P2 receipt; arbitrary
   remote fields are discarded (see the [control response contract](cutover.md#authenticated-control-contract)).
4. P3 `Take over production ownership at the read epoch`: one POST with
   exactly `{"action":"takeover","expectedEpoch":<P2 epoch>,"actor":...}`.
   The actor is `github-actions:<run id>:<guarded SHA>` (audit label only;
   authentication is the bearer token). The explicit release (`true` only in
   these steps) authorizes unparking; a routine deploy never unparks. Only
   5xx POSTs retry inside a bounded window with the epoch re-read first; a
   5xx after a committed takeover is confirmed by GET, never re-posted.
   401, 400, 405 and 409 never retry. Every refused state answers with the
   design's documented code (401/400/405 outside the fence vocabulary, 409
   on epoch conflict, otherwise 503 `ownership_fenced` with `no-store`).
5. P4: the `/health` + `/readyz` gate above runs the first owned probes
   (one container start, revision/build-ID match, single gateway session),
   then `Re-read the active production version after takeover` plus
   `Confirm the taken-over version still serves` prove the taken-over
   version still serves 100%.

**Secrets.** GitHub `production` Environment only — no host-held secrets, no
new secret surface. `PRODUCTION_OWNERSHIP_CONTROL_TOKEN` (Environment
secret, ≥32 chars; provisioning/rotation is a separate governed step, never
part of takeover) is read only inside the `production`-gated job and never
forwarded into the container. `PRODUCTION_WORKER_URL` (repository-level
non-secret variable — see item 2 above for why the guard needs it at
repository scope) must be `https://` and differ from `STAGING_WORKER_URL`; the
job and the client both refuse otherwise, and the client never follows
redirects.
Receipts, logs and cards name only bindings, version IDs and fixed refusal
words — never secret values.

**Rollback.** On any failed gate, follow the ordered checklist in
[cutover-rollback-runbook.md §4](cutover-rollback-runbook.md#4-ordered-rollback-steps)
and the full procedure in [cutover.md §Rollback](cutover.md#rollback-preserve-next-window-writes-before-reopening-legacy):
fence the singleton first (`fence` action of the same client, with the
current readback epoch and the explicit release), reconcile before
reopening, then revert traffic with a `rollback=<previous version-id>`
dispatch from the watch header. The same guard, Environment approval and
takeover order apply to the revert.

### Read production ownership without starting the bot

After deploy runs using the old queue policy finish, dispatch
**Actions → production-ownership-status** on `main` with no inputs. Cancel
any waiting status run or blocking promotion when recovery needs the lane. Find the receipt under
**Read bracketed production ownership status** in the job log.

## `PRODUCTION_AUTO_APPROVE`

The repository variable `PRODUCTION_AUTO_APPROVE` is unset by default. Only the
exact value `true` changes the guard. With it set, the guard:

- accepts a `production` Environment with no required reviewers, provided the
  latest `deploy-staging` run on the SHA is a completed success. With no
  reviewers and the variable unset, the guard refuses;
- accepts a rollback with no reviewers only when its `rollback`, `image` and
  `sha` match a verified rollback snapshot (see **Roll back**); any other
  rollback target still needs a human reviewer;
- never applies to a live-SHA takeover redeploy (`allow_unstaged`): it waives
  the staging history the automated approval vouches through, so it still
  needs the human Environment reviewers and is refused until one is added;
- records `Approval: automated (PRODUCTION_AUTO_APPROVE)` (or, for a
  snapshot-backed rollback, `Approval: automated rollback`) in the run summary.

It does not remove reviewers. If the Environment has required reviewers,
GitHub still pauses the `production` job until one of them approves, and the
variable only adds the staging check.

When the Environment has no reviewers, setting the variable removes the human
approval step from production dispatches. A repository administrator sets it
under Settings, then Secrets and variables, then Actions, then Variables. Who
approves production is a CEO and CISO decision, so enabling the variable needs
their decision first. The guard does not record who set the variable or why.
Read the variable and the Environment's reviewers again before each dispatch.

## TWO Music

The music control Worker (`wrangler/music.wrangler.toml`) deploys only through
`deploy-music-production.yml`, a manual dispatch from `main` with one exact
SHA. Its guard requires the SHA on `main` and main-only `staging` or
`production` Environments; `staging` and `production` also need green `ci-ok`
and `worker check` in the latest `check.yml` attempt (drain does not). Every upload is tagged with the SHA, and each job verifies that
Cloudflare serves exactly that version at 100%
(`wrangler/scripts/music-deploy.py`). Reruns are refused; dispatch again.
Uploads verify the private Discord relay before deploying Music. Keep the
relay RPC compatible with the serving Music Worker through recovery.
The one other upload path is staging-only: `deploy-music-staging.yml` runs the Phase 4c joins and
leaves staging at pool 0 (docs/music-voice-node-spike.md). Its `music qualify run` uploads never
satisfy the staging-first check, so promotion still needs a `staging` action upload.

| Action | What it does |
|---|---|
| `staging` | Uploads the SHA to `two-music-staging`. Default to pool 0 with public routing disabled. Set `staging_interactions` to enable pool 2 and its signed Discord interactions on the staging Workers.dev hostname while production has never held the shared apps. |
| `production` | Staging must serve the SHA from a successful first-attempt `staging` run of this workflow. Before arming a production pool, the guard requires that staging version to serve pool 0 and checks Cloudflare for a current stopped record for every known staging player. Then uploads the SHA to `two-music-production`. |
| `drain` | Production must already serve the SHA, uploaded by a `production` or `drain` run of this workflow (even one that failed after uploading), so drain never ships new code. CI is not rechecked, so a later CI rerun cannot block rollback. Redeploys it with `MUSIC_POOL_SIZE` 0: renewals are refused and every identity's container exits. Confirm in Cloudflare that every music container has exited. |
| `catalogue-staging`, `catalogue-production` | Compares the music service's intended fingerprint with a fresh, complete service-account sweep and the published search index on the serving SHA. Records the three counts and digests. |

The initial active production pool has one player. Two-bot declares
`TWO_MUSIC_ENABLED` in `[env.production.vars]`. `check-env-bindings.py`
requires the production `MusicControl` service binding when Music is enabled.
Production secrets (`MUSIC_CONTROL_HMAC`,
`NNTUNE_API_KEY`, `NNTUNE_API_BASE`, `NNTUNE_ACCESS_CLIENT_ID`,
`NNTUNE_ACCESS_CLIENT_SECRET`, `NNTUNE_STREAM_ORIGIN`, `MUSIC_GUILD_ID`, `MUSIC_BOT_TOKEN_n`,
`MUSIC_BOT_APP_n`, `MUSIC_BOT_PUBKEY_n`) are Worker secrets. A production deploy
replaces any dashboard-set plain var.

**Worker secret slots.** An operator sets these with
`WRANGLER_LOG_SANITIZE=true CLOUDFLARE_ACCOUNT_ID=<account> npx wrangler secret put <NAME> --name two-music-staging`
(or `--name two-music-production`), piping each value from its operator secure
store, never from a log, thread or PR. `<account>` is the Cloudflare account
the protected workflow deploys to (its `CLOUDFLARE_ACCOUNT_ID`), so a cached
login to another account cannot receive the secret. The explicit
`WRANGLER_LOG_SANITIZE=true` keeps the value out of Wrangler's on-disk debug
log even if the shell inherited `false`. Always pass `--name`: run from
`wrangler/` without it, Wrangler reads the two-bot config and writes the secret
to two-bot. Each `secret put` immediately deploys a new, unstamped version of
the code already served, outside the SHA-tagged workflow, and the promotion and
drain checks refuse it. So write every slot while that Worker serves pool 0
and before its qualifying upload. After the last write, dispatch
`deploy-music-production.yml` (`staging` for staging, `production` for
production) for the SHA that should be served, and confirm it verifies that
SHA at 100% before any promotion or drain. If the Worker must stay drained,
that SHA must commit `MUSIC_POOL_SIZE = "0"`: `production` serves the
committed pool, so re-uploading a drained SHA with a nonzero pool restores it.

| Secret | Value |
|---|---|
| `MUSIC_BOT_TOKEN_n`, `MUSIC_BOT_APP_n`, `MUSIC_BOT_PUBKEY_n` | Bot token, application ID and interactions public key of pool identity `n`. The one-room qualification uses S1 as the player and S2 as its listener. Saturation uses S1 and S2 as players and gives slot 3 a disarmed token while it tests contention. Disarm overwrites all three Worker tokens with `disarmed`. Restore the real tokens before a later staging phase. |
| `MUSIC_STAGING_RESERVED01_TOKEN`, `MUSIC_STAGING_S3_TOKEN` | Protected `staging` Environment secrets for the two saturation listeners. The qualification runner verifies S3 is out of voice before arming, keeps both tokens off the Worker, and checks for a positive DAVE receive count from the allocated player in each of the first two rooms. The third and fourth rooms exercise capacity and slot reuse. |
| `LISTENBRAINZ_TOKEN` | Optional token for the community ListenBrainz account. Leave it unset to disable now-playing and public play history. |
| `MUSIC_GUILD_ID` | The guild of that environment (`MUSIC_STAGING_GUILD_ID` for staging). |
| `MUSIC_PLACEHOLDER_IMAGE_URL` | Approved HTTPS fallback artwork. The playback card requires this slot even when the music service returns a track cover. |
| `MUSIC_CONTROL_HMAC` | 64 lowercase hex characters, the same value on two-bot of that environment. Two-bot's music routes turn on only when it also has `TWO_MUSIC_ENABLED = "1"` and the `MUSIC_CONTROL` binding, so the key alone changes nothing. |
| `MUSIC_CATALOGUE_HMAC` | 64 lowercase hex characters, shared with the matching protected GitHub Environment. Set it before the SHA-tagged upload used for coverage. |
| `NNTUNE_API_BASE` | The music service's API origin. |
| `NNTUNE_ACCESS_CLIENT_ID`, `NNTUNE_ACCESS_CLIENT_SECRET` | The music service's Cloudflare Access service token for the music bot. Its API sits behind Access until launch, so a call without the pair gets a 302 to the Access login page. Set both or neither. Blank or whitespace values are refused. |
| `NNTUNE_STREAM_ORIGIN` | The music service's stream Worker origin. It is separate from the API origin. |
| `NNTUNE_API_KEY` | The music service's service-account key (`ntk_…`). The music service issues it. Until it is set, catalogue sync fails closed and retries every minute. |

The music service delivers its values (key, Access pair, API base and stream origin) to
the operator secure store; copy them into these slots unchanged. A playback
container receives the music service variables only when the whole set is present
and valid, otherwise none of them, so fixture playback never runs with a
partial credential. The music service's default plan allows three concurrent streams and
no billing, which matches the largest pool (`MUSIC_POOL_SIZE` 3).

**Catalogue coverage.** Set `MUSIC_CATALOGUE_ORIGIN` to the Worker HTTPS origin
in each protected Environment. Use distinct `MUSIC_CATALOGUE_HMAC` keys for staging
and production, set before uploading the SHA that will serve the probe.
Rehearse on staging Workers.dev while `staging_interactions` is enabled. The probe
works at pool zero and needs a fresh full sweep and index scan within 590 seconds.

Dispatch from protected main with the serving `sha` and the music service's independent
`expected_catalogue` as `count:sha256`. Count unique playable recording MBIDs and
hash their sorted lowercase ASCII, each followed by LF. Retain the passing run.

For a staging playback proof, install the staging secrets first and use the
same `MUSIC_CONTROL_HMAC` on `two-bot-next-staging`. Deploy the staging
slash-command bot with its `MUSIC_CONTROL` service binding and run the
protected music staging upload with `staging_interactions` checked. After
the upload, set the S1 and S2 Discord Interactions Endpoint URLs to
`/interactions/1` and `/interactions/2` on the staging Workers.dev hostname
and confirm Discord accepts each URL. A fresh staging dispatch with
`staging_interactions` unchecked drains the pool and removes public routing.
Clear the Discord endpoint URLs when handing off the apps.

**First rollout order** (each step through its own protected path):

1. `production-migrate.yml` for the music migration, then reapply the role
   plan; `two-bot db roles verify` must read 0.
2. Qualify Discord playback and controls against the production music service in staging
   while production has no Music Worker and the source pool remains zero.
   Drain staging and verify current stopped records for every known player.
   If Cloudflare has lost a player's record, repeat the protected rehearsal
   and drain while staging can still arm.
3. Keep the two-bot Music flag off while provisioning the dormant production
   Music Worker. With staging disarmed, use `deploy-music-production.yml`
   `staging` then `production` at the same reviewed pool-zero SHA.
4. Confirm identity 1's guild install. Set the production Worker secrets and
   public route, and verify the music service's production prerequisites. Set the
   Discord interaction endpoint after the production pool is armed.
   Coordinate privacy publication in the same release window.
5. Hand the apps over with staging `MUSIC_POOL_SIZE` 0 and staging routing
   disabled. Clear the staging Discord interaction endpoints. The promotion
   guard matches current stopped records to every known player in the serving
   staging `MusicBot` namespace. Keep production at pool 0 until those
   records pass on the exact staging upload used for promotion.
6. Activate in two reviewed changes. First, deploy the production container and
   `MUSIC_POOL_SIZE = "1"` through `staging` then `production` using the same
   SHA. Point identity 1's Interactions Endpoint URL at the production route
   and confirm the Discord validation PING. Verify that the preceding bot
   release is serving with Music off and that both production Workers have
   the matching Music signing key. Then merge the production `MUSIC_CONTROL`
   binding and `TWO_MUSIC_ENABLED = "1"` and deploy through
   `deploy-production.yml`. Find an admitted track and verify that playback
   starts the container and reaches the guild. Watch for at least 30 minutes
   and through the first runs of scheduled work. Roll back on a regression.

Run `catalogue-production` on the serving Music SHA and retain the three counts
and digests. Search for a new ingest and confirm audible playback in the guild.

**First-launch rollback:** verify `PRODUCTION_AUTO_PROMOTE_DISABLED=true`
before dispatching the rollback and set it to `true` if needed. Restore the
two-bot version with `TWO_MUSIC_ENABLED = "0"`, run `drain` on the live Music
SHA, and confirm the player has exited. Keep automatic promotion disabled and
hold explicit forward deploys until `main` again declares
`TWO_MUSIC_ENABLED = "0"` and `MUSIC_POOL_SIZE = "0"`. Identity 1 stays
provisioned for a later rollout.

**Lyrics activation.** Set `TWO_MUSIC_LYRICS_ENABLED` only at the GitHub
Environment level for `staging` or `production`. The protected Music and
two-bot uploads pass `0` unless that setting is `1`. The Lyrics button and
`/music lyrics` also require a build that includes the lyrics views and
forwards the setting to the bot container. After qualifying that build and
verifying the music service's production lyrics endpoint, set the variable to `1` for
the intended Environment and deploy both Workers through their protected
workflows, with the Music Worker first. Explicit dispatches can reuse qualified
source SHAs when the protected workflows admit them. Record the setting and
both serving version IDs. If a redeploy fails, use the protected recovery path
and verify both effective flags before closing out.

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
  [staging-rollout-gate.md](staging-rollout-gate.md)). Any mismatch with the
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

## Deploy-timer mapping (parity §4)

Verified 2026-10-02 against [parity.md](parity.md) §4 "Scheduled jobs &
timers". All shipped schedules match; the one absence is the documented DROP.
No timer is changed by this slice.

| Timer unit | `OnCalendar` as shipped | Parity §4 expectation | Verdict |
|---|---|---|---|
| `deploy/two-bot-next-backup.timer` | `*-*-* 04:17:00` (`RandomizedDelaySec=300`) | nightly DB→S3, daily 04:17 | match |
| `deploy/two-bot-next-guild-config-backup.timer` | `*-*-* 04:31:00 UTC` (`RandomizedDelaySec=10m`) | sealed Discord config snapshot, daily 04:31 UTC | match |
| `deploy/two-bot-next-restore-drill.timer` | `*-*-01 05:30:00` (`RandomizedDelaySec=600`) | monthly; [backup.md](backup.md): 1st, 05:30 | match |
| *(no `*-rules-gate*.timer` shipped)* | absent | `two-bot-rules-gate-timeout.timer` (gate-stuck report, daily 04:43) is **DROP** as runtime — on-demand report post-cutover | intentional absence, not drift |

`RandomizedDelaySec` spreads the actual fire time after the calendar time, so
the watch log must not treat the calendar minute as exact. See
[backup.md](backup.md) for what each timer runs.
