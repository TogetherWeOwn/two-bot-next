# Release candidates

A merge to `main` does not change production, publish a release or post to Discord.
Production changes only when the owner approves one release candidate. A candidate names one
commit, the pull requests it adds, and the exact files that ship.

**No approval key is enrolled today, so every promotion is refused.** That is on purpose. Read
[Turn promotion on](#turn-promotion-on) before you enroll one.

`scripts/release_candidate.py` is the contract. This page explains it.

## The steps

| Step | Where | Changes production |
| --- | --- | --- |
| Prepare | `release-prepare.yml`, dispatched on `main` | No. It builds, plans migrations with the read-only login, and dry-runs the deploys |
| Find | `python3 scripts/release_candidate.py list` | No |
| Approve | The owner's own machine and security key | No |
| Promote | `deploy-production.yml`, `deploy-music-production.yml` or `release.yml` | Yes, after `release-gate.yml` accepts the candidate |
| Check | The `release-result-<component>-<digest>` artifact of that run | No |

Give prepare a full commit with green CI, the scopes, a risk note and a recovery note. It runs none
of that commit's code until it has proved that the ID is a commit on `main`. A branch or tag name, a
tag object, a branch commit and a fork's commit are refused. Each build job starts from `main` and
proves it again (`.github/actions/checkout-main-commit`).

Production can be many merges behind `main`. So prepare also checks every added migration against the
release production serves, not only against the merge before it. A column that the live release still
reads cannot be dropped, even when a later merge already stopped using it.

| Scope | Ships through | Files |
| --- | --- | --- |
| `worker` | `deploy-production.yml` | container image, Worker bundle |
| `migrations` | `deploy-production.yml`, before the Worker | plan, runner |
| `music` | `deploy-music-production.yml` | player image, both Worker bundles. A [drain](#stop-music) has none |
| `publication` | `release.yml` (nightly and stable) | release notes |

### The pilot leaves publication out

The pilot promotes `worker`, `migrations` and `music`. Do not prepare a candidate with `publication`.
Worker, migrations and Music need no tag. A release does, and the tag ruleset of
[step 5](#turn-promotion-on) stops it:

- **Read in this repository:** `release.yml` creates the tag with the built-in `GITHUB_TOKEN`.
- **Documented by GitHub:** when a ruleset restricts creations,
  [only those with bypass permission](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets#restrict-creations)
  can create a matching tag.
- **Reported by two other projects:** GitHub refused its own Actions app as a bypass actor, with
  "must be part of the ruleset source or owner organization"
  ([first](https://github.com/MMoMM-org/miyo-tomo-hashi/issues/187),
  [second](https://github.com/ktsu-dev/.github/issues/8)). Neither report is about a tag ruleset.
- **Not tried here:** the ruleset itself, and a release while it is on.

So expect every nightly and stable release to fail at its tag while the ruleset is on. An approval for
it is used up by then. Publication can come back when `release.yml` makes its tag with the token of an
app that the ruleset lets through. That is a separate change, and it is not written.

## The candidate

A prepare run uploads two artifacts. `release-candidate` holds one file, `manifest.json`, for the
Inbox and for the owner. `release-payload` holds the same manifest and every file it names. The
SHA-256 of `manifest.json` identifies the release. The digest of the artifact archive only says
that a download is complete.

The manifest (`two-bot-release/1`) holds:

- the repository name and ID, the source commit, `kind`, `urgency`, and the risk and recovery notes
- per scope, the commit production served (`baseline`) and each pull request added or removed.
  GitHub confirmed that each one merged into `main` as that commit
- for `worker`, `migrations` and `music`, the ID of the Cloudflare version that served (`version`).
  Two builds can share a commit. They never share a version
- the SHA-256 of every payload file, and the variables that change a deploy
- the CI run and the dry runs that passed. A candidate exists only when all of them did. Only a
  [drain](#stop-music) names no CI run
- the prepare run, and when the candidate was made and expires (72 hours by default, 168 at most)

`scripts/fixtures/release-candidate/` holds two sealed candidates for offline tests: a release and
a drain. `expected.json` and `music-drain-expected.json` say what a reader must conclude from them.
The commits and pull requests are real. The payload, run IDs, version IDs and times are made up.
Every reader of the contract tests the same bytes. Rewrite them with
`python3 scripts/release_candidate_fixture.py`.

### What the Inbox must read

The schema is still `two-bot-release/1`. Two things are new.

`worker`, `migrations` and `music` each need `version`, the ID of the live Cloudflare version that the
release replaces. A manifest without it is invalid. The release fixture changed with it, so take the new
bytes. Show it next to `baseline`.

A drain is a new kind of manifest:

- `components` is only `music`, with `action: drain`. `baseline` equals `source_sha`. `adds` and
  `removes` are empty.
- `files` and `settings` are empty, and `dry_run.ci` is `null`. In any other candidate a missing CI
  run is invalid.
- Show it as "stop Music", never as a release without changes.

In the output of `list`, `changes` now has `version` for those three, and `changes.music` has `action`.
`baseline_action` is still `release`, `production` or `drain`. It now describes what Cloudflare
serves, not the newest green run. A run has one `release-result-*` artifact, from the first attempt that
could report. A rerun does not replace it.

## The gate

`release-gate.yml` refuses unless all of these hold:

- the run is a first attempt, dispatched on protected `main`
- the environment of every bot job that the candidate needs exists, allows only `main`, and has a required
  reviewer and no admin bypass. The `guard` job of the Music workflow asks the same, also for a drain.
  See [the environments](#the-environments-of-the-release-jobs)
- the candidate came from a successful first attempt of `release-prepare.yml` on `main`
- the manifest is the named one, has not expired, and covers this component
- Cloudflare still serves all traffic from the approved version, that version still names the
  baseline commit, and the pull requests are exactly the approved ones. Preparation asks the same
- `/readyz`, when it answers, names that commit too. With migrations it has to answer
- CI on the commit, the variables, and the gate and production workflows have not changed since. A
  drain skips the CI part only
- every payload file matches its digest
- this component has not used this approval before
- an enrolled security key signed these exact bytes for this purpose
- the signature says that somebody touched the key when it signed. `ssh-keygen` accepts a signature
  without a touch, so the gate reads the flag itself, from the same signature that `ssh-keygen`
  verified. The key signs that flag, so nobody can add it later

A job can wait hours for a reviewer, for the queue or for a staging player. So right before it changes
something, each job compares the live version with the approved one and the expiry with the clock
again. The Worker and Music jobs ask Cloudflare. The migration job has no Cloudflare token, so it reads
the version and the commit from `/readyz`. A publication replaces nothing, so it checks only the expiry.
Only the rollback of a failed deploy ignores both. When a candidate expires between its migrations and its Worker, the migrations stay.
They are safe for the release that is live.

A dispatch input, a comment, a green check, `PRODUCTION_AUTO_APPROVE` or the GitHub login of the
person who dispatched is never an approval. Agents share that login. Urgent and recovery
candidates pass the same gate.

A later merge does not change a candidate or make it stale, and neither does a promotion of another
component. Another promotion of the same component does, also when it ships the same commit. If that
promotion is rolled back, the approved version serves again and the candidate fits again. A refusal costs nothing, but a promotion that starts uses up the approval, also
when it fails. Prepare a new candidate to try again.

### Approve

1. Download `release-candidate` from the prepare run and read `manifest.json`.
2. `ssh-keygen -Y sign -f <security key> -n two-bot-next-release manifest.json`, and touch the key
3. Dispatch the production workflow with the run ID, `sha256sum manifest.json` and
   `base64 -w0 manifest.json.sig`.

One signature approves every scope in the manifest, once each. To decide about Music alone,
prepare a candidate with only `music`.

### Urgent releases

`urgency: urgent` tells the approver to look now. It skips nothing. The source must be on `main`,
and the candidate carries everything that merged since production's baseline. If some of that must
not ship, merge its revert first. A hotfix branch is refused. There is no isolated path around
`main`, and one needs its own review before it can exist.

## Results

A scope counts as `succeeded` only when its own job ran and production then reported the approved
state. A skipped job is never a success.

| Scope | Evidence |
| --- | --- |
| `worker` | `/readyz` reports the source commit |
| `migrations` | the ledger gained exactly the planned versions |
| `music` | Cloudflare serves this run's upload of the commit, or for a drain the same version with pool 0 |
| `publication` | the published release and its tag point to the commit |

Other outcomes are `failed`, `rolled_back`, `no_change` (nothing was pending) and `unverified` (nobody
could read the evidence). Treat `unverified` as unknown and look at production.

`rolled_back` needs two things. The old commit answers again, and the rollback left proof that it put
back the same Worker version and image that the snapshot recorded before the deploy. `observed.rollback`
in the result names them. A green rollback job is no proof. It is also green when the deploy
changed nothing, and then the result is `failed`. A rollback that cannot fetch its snapshot fails, and
so does the result. Look at what production serves in both cases.

The result is a report. It never decides what counts as live. Music reads that from Cloudflare, and an
unreadable or unproven answer stops the promotion. So a red report cannot make an older release look
current.

A rerun reports what the first attempt did. It keeps a result that exists. If the report itself
failed, it reads the first attempt's jobs, because a job that runs again only refuses.

## Recover

- **A failed Worker deploy** rolls back in the same run, on the first attempt only. If the rollback
  job fails too, do not re-run it. It refuses, because its snapshot is from before that attempt and
  production may serve a later release by now, even of the same commit. Look at what production
  serves, then prepare a new candidate from there.
- **A bad Worker release:** merge a revert and promote it. Migrations are never undone.
- **Music:** prepare with `kind: recovery` and `music_action: production` to go back to a commit that
  staging serves. This also works after a half-finished release, because the baseline is what
  Cloudflare serves. To stop Music at once, [drain it](#stop-music).
- **A publication** that made its tag and then failed: prepare again. The version moves on.

A commit older than this process cannot be a candidate. Only a drain can name one.

### Stop Music

A drain stops the Music version that is live, and nothing else. It works when CI on that commit is
red or ran again, and when the commit is older than this process.

1. Dispatch `release-prepare.yml` with scope `music`, `kind: recovery`, `music_action: drain` and the
   commit that Music serves. It builds nothing, and it refuses any commit but the live one.
2. Read and sign the manifest like any other. It names the commit and the Cloudflare version ID.
3. Dispatch `deploy-music-production.yml` with `action: drain`. It waits its turn behind other Music
   runs, also a staging qualification. Cancel those first when it cannot wait.

The drain job runs the tooling on `main`, never code from the commit it stops. It checks that
Cloudflare still serves exactly that version and that no newer upload waits. Those reads take time, so
it compares the approval's expiry with the clock once more. Then it changes one setting,
`MUSIC_POOL_SIZE`, to 0. Cloudflare keeps the code and copies every other binding. The job
reads the new version back and fails if the code, a binding or the runtime differs. Confirm that every
Music container has exited.

The live version ID changes with the drain, so the same approval cannot run twice. If Music moved on,
prepare again. If Cloudflare cannot be read, or a person edited the Worker by hand, the drain refuses.
Then only the Cloudflare dashboard can stop Music, from the owner's account.

**A release never gets these exemptions.** The gate accepts a candidate without CI only when it is a
drain, holds no file and names no other scope. To resume Music, promote a commit that staging serves
with `music_action: production`.

## Turn promotion on

The signer list, `.github/release-approvers`, is a file on `main`. So is the gate that reads it.
Whoever can merge can replace both. A key therefore proves nothing until a routine merge cannot
touch them. Do these steps in this order, from an account that agents cannot use:

1. Give agents a login without admin rights. Keep an owner-only account with its own second factor.
2. Add `.github/CODEOWNERS` with these lines last, because the last match wins. Use the login of the
   owner-only account:

   ```text
   /.github/           @OWNER-ACCOUNT
   /scripts/           @OWNER-ACCOUNT
   /wrangler/scripts/  @OWNER-ACCOUNT
   .gitattributes      @OWNER-ACCOUNT
   ```

   Whole folders, also for files that do not exist yet. A list of files is not enough: Python looks
   in the script's own folder first, so a new `scripts/tempfile.py` would run inside the gate and
   could admit anything. `.gitattributes`, in any folder, can change the bytes that a checkout writes.
   A test follows what the release workflows run and fails when a file is outside these lines. Files that
   a job takes from the approved commit are covered by the approval of that commit.
3. Add an organization ruleset for `main` that requires a code owner review, dismisses it on a new
   push, and has no bypass, also not for admins. A repository ruleset is not enough, because a
   repository admin can edit it. With 0 required approvals the rule may block nothing:
   [another project measured](https://github.com/bop-clocktower/canary/issues/1983) that such
   a pull request could merge without the review, and that 1 required approval stopped it. That is
   not tried here, so the test at the end of this section decides.
4. Create `production-release` and `production-migrate-apply-release`, as described in
   [the environments](#the-environments-of-the-release-jobs). Do it before this workflow's first run. Give
   `production-backfill` the owner account as required reviewer too, without admin bypass. Until the old
   credentials are deleted, `production` and `production-migrate-apply` need the same: any workflow on
   `main` can read their secrets without calling the gate. Today those two have only a branch policy.
5. Add a tag ruleset for `v*` that only the owner can pass. `release.yml` very likely cannot be let
   through as it is, so this [stops publication](#the-pilot-leaves-publication-out).
6. Create the key on the device:
   `ssh-keygen -t ed25519-sk -O challenge=<file> -O write-attestation=<file>`. Check the attestation
   against the maker's certificate. **The key type does not prove any of this.** `sk-` is only a
   format, and the tests here make such keys in software. It also does not say whose key it is. The
   owner confirms the fingerprint to the reviewer in person, or over a channel that agents cannot use.
7. Merge the key in its own pull request. Delete the `Enrollment` test in
   `scripts/test_release_workflows.py` in that change.

An independent reviewer then confirms each setting, with a routine account that tries to merge a
change to the signer list, and a new file in each of the three folders, and fails. The gate refuses ordinary SSH keys, extra key options and signatures without a
touch. The touch flag is only as honest as the device that sets it, and it never says who touched it.
The gate also refuses a candidate that was prepared before the signer list or the gate changed. That
detects a change. It does not prevent one.

### The environments of the release jobs

| Environment | Jobs | Secrets it must hold |
| --- | --- | --- |
| `production-release` | `deploy` and `rollback` of `deploy-production.yml`, `production` and `drain` of `deploy-music-production.yml`, `status` of `production-ownership-status.yml` | `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_ACCOUNT_ID`, `PRODUCTION_OWNERSHIP_CONTROL_TOKEN` |
| `production-migrate-apply-release` | `migrate_apply` of `deploy-production.yml` | `TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL` |

Both allow deployments from the branch `main` only, have the owner account as required reviewer, and do
not let admins bypass that. Leave "Prevent self-review" off when the owner also starts the runs. Set no
variables there: a variable of an environment replaces the repository variable that the gate checked. Never
store these four names as repository secrets. A job would find them there when its environment is empty.

**GitHub creates a missing environment by itself, without protection, as soon as a job names it**
([documentation](https://docs.github.com/en/actions/how-tos/deploy/configure-and-manage-deployments/manage-environments)).
So the gate and the Music `guard` job, which name no environment, look first and refuse. Nothing has
changed then, and the approval is not used up. The reviewer is needed whatever `PRODUCTION_AUTO_APPROVE` says.
If somebody created the environment by accident, protect it before you store a secret in it.

GitHub does not tell a workflow which secrets an environment holds. So each job checks its own, before it
uses any of them, and names the missing ones. The approval is used up by then. When migrations
ran and `production-release` turns out to be empty, the migrations stay. They are safe for the release
that is live. No check can see whether a value is right. `catalogue-production` also needs the secret
`MUSIC_CATALOGUE_HMAC`, which no environment holds today. Its own step refuses without it.

Expect each job to wait for its own review: a Worker release with migrations asks twice. **A rollback asks again,**
and production stays as the failed deploy left it until then. The next deploy waits behind it. See
[A rollback that waits](production-deploy.md#a-rollback-that-waits).

`production-metrics-readback.yml` stays in `production`. It only reads, with its own
`PRODUCTION_METRICS_SCRAPE_TOKEN`. GitHub Deployment records also keep the name `production`. It says
where a commit runs, and holds no credential.

## Cut over

Merging this change stops automatic production deploys at once. Nothing can ship, urgent fixes
included, until promotion is on. Finish the steps above first, or accept that freeze. Reverting this
change brings back a deploy on every merge, and the revert itself deploys.

Before anyone may merge without the owner's review:

- [Isolate the old workflow credentials](#isolate-the-old-workflow-credentials).
- Put the tag ruleset of step 5 in place.
- Wait for the last automatic deploy to finish, and for the queues of `two-bot-production` and
  `deploy-music` to be empty.
- Teach the Inbox reader the new job names. Its rules for old runs stay.

## Isolate the old workflow credentials

Nothing in this repository can fix old runs. GitHub runs the workflow file of the commit that a run
belongs to, with the secrets that exist now, and allows a re-run for 30 days. The new guards are not
in those files.

| Old entry point | What it can still do |
| --- | --- |
| Re-run of only the `rollback` job of an old `deploy-production` | **It restores the version from before that old deploy,** over anything newer. Its snapshot is kept for one day |
| Re-run of all of an old `deploy-production` | **Its migration job runs** before its deploy refuses because the commit is not the head of `main` |
| Re-run of an old nightly or stable `release` | **It publishes and announces.** It has no environment and no gate |
| A new tag on an old commit | **It starts the old `release.yml`** |
| Re-run of an old `deploy-music-auto` | It dispatches `action=release` with only a commit. The new gate refuses |
| Re-run of an old `deploy-music-production` | Nothing. The old file refuses reruns |
| A branch with an old workflow | The environments refuse any ref but `main`. `release.yml` uses no environment, so step 5 must cover it |

The owner does one of these. Neither is done yet:

- **Quarantine.** The workflows already read only the [new environments](#the-environments-of-the-release-jobs).
  1. Before the merge, create both. Issue a second Cloudflare token and a second migrator login and store
     them only there, with the account ID and the current ownership token. Old and new credentials both work
     until step 3.
  2. After the merge, wait until the last old deploy has finished. Then replace the ownership token
     in the Worker and in `production-release`. The Worker accepts only one, so nothing may deploy at that
     time. Give the new Worker version the full live commit as its message, or [the gate refuses it](#limits).
  3. Revoke the old Cloudflare token and the old migrator login. Delete the old values from `production`
     and `production-migrate-apply`. Only `PRODUCTION_METRICS_SCRAPE_TOKEN` stays in `production`.

  Old runs then find nothing that works. Copying an old value into a new environment does not do this: the
  value would still work for whoever has it, so revoke it.
- **Expiry.** Keep the owner's review on every merge until 30 days after the last run of an old file.
  The required reviewer from step 4 also covers old runs of jobs with an environment in that time.

Publication has no credential of its own. The tag ruleset stops an old `release.yml` from making a
tag. It does not stop a re-run that creates or edits the GitHub Release of a tag that exists. Only
expiry covers that, or the repository setting that makes releases immutable, for releases made after
it is on. The ruleset also does not stop a re-run of only the old `announce_discord` job, which posts with the
repository secret `DISCORD_RELEASE_WEBHOOK_URL`. That secret is not set today. Keep it unset. To
announce again, store a new webhook in a protected environment and give the new job that environment.

## Cadence

Recommended for the pilot: prepare every four hours, on UTC time. Preparation only. Nothing approves
or promotes on a schedule. This is not active. `release-prepare.yml` has no schedule, and adding one
is a separate change.

## Limits

- No test ran against live GitHub, Cloudflare or the database. The first live preparation is the
  first full build.
- The used-approval record is an artifact kept for 90 days. A repository admin can delete it. The
  baseline check still refuses a repeat after a successful release.
- The candidate does not repeat `pr-verdict`. The branch rules enforce it before a merge.
- A drain uses Cloudflare's settings patch for a Worker. Cloudflare marks that endpoint as deprecated
  and names no end date. If it goes away, the drain fails and Music keeps running.
- The live versions need `PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN` in the `staging` environment. It
  exists and reads production Workers today. Nobody has used it yet for deployments and versions, which
  need the same Cloudflare permission.
- When `/readyz` cannot be read, a candidate with migrations is refused, in preparation and at the gate.
  Without migrations, Cloudflare alone names the version and its commit, so a production that is down can
  still get a fix. No Deployment record is read.
- No Worker or migration candidate is possible while traffic is split over two versions, while the live
  version does not carry its commit as message, or while `/readyz` names another commit than Cloudflare.
  A dashboard edit, or a secret changed without that message, causes the second. A half-finished rollback
  causes the third. The owner repairs that by hand first.
- Wrangler uploads for a while after the last look. The concurrency groups keep other promotions out in
  that time. They do not stop a person with a Cloudflare login.
- The Music version is that of the player Worker. Its Discord delivery Worker always ships in the same
  promotion and has no version of its own in the manifest.
- `production-statbot-backfill.yml` changes production data by hand and is not a release. Its required
  reviewer is the shared login, so step 4 covers it too.
- `catalogue-production` only reads, and stays ungated.
