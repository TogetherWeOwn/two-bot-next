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
| Approve | The owner's own machine and hardware key | No |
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
| `music` | `deploy-music-production.yml` | player image, both Worker bundles |
| `publication` | `release.yml` (nightly and stable) | release notes |

## The candidate

A prepare run uploads two artifacts. `release-candidate` holds one file, `manifest.json`, for the
Inbox and for the owner. `release-payload` holds the same manifest and every file it names. The
SHA-256 of `manifest.json` identifies the release. The digest of the artifact archive only says
that a download is complete.

The manifest (`two-bot-release/1`) holds:

- the repository name and ID, the source commit, `kind`, `urgency`, and the risk and recovery notes
- per scope, the commit production served (`baseline`) and each pull request added or removed.
  GitHub confirmed that each one merged into `main` as that commit
- the SHA-256 of every payload file, and the variables that change a deploy
- the CI run and the dry runs that passed. A candidate exists only when all of them did
- the prepare run, and when the candidate was made and expires (72 hours by default, 168 at most)

`scripts/fixtures/release-candidate/` holds one sealed candidate for offline tests.
`expected.json` says what a reader must conclude from it. The commits and pull requests are real.
The payload, run IDs and times are made up. Every reader of the contract tests the same bytes.
Rewrite it with `python3 scripts/release_candidate_fixture.py`.

## The gate

`release-gate.yml` refuses unless all of these hold:

- the run is a first attempt, dispatched on protected `main`
- the candidate came from a successful first attempt of `release-prepare.yml` on `main`
- the manifest is the named one, has not expired, and covers this component
- production still serves the baseline, and the pull requests are exactly the approved ones
- CI on the commit, the variables, and the gate and production workflows have not changed since
- every payload file matches its digest
- this component has not used this approval before
- the approval signs these exact bytes with an enrolled hardware key

A dispatch input, a comment, a green check, `PRODUCTION_AUTO_APPROVE` or the GitHub login of the
person who dispatched is never an approval. Agents share that login. Urgent and recovery
candidates pass the same gate.

A later merge does not change a candidate or make it stale. Another promotion of the same
component does. A refusal costs nothing, but a promotion that starts uses up the approval, also
when it fails. Prepare a new candidate to try again.

### Approve

1. Download `release-candidate` from the prepare run and read `manifest.json`.
2. `ssh-keygen -Y sign -f <hardware key> -n two-bot-next-release manifest.json`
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
| `music` | Cloudflare serves this run's upload of the commit |
| `publication` | the published release and its tag point to the commit |

Other outcomes are `failed`, `rolled_back` (the old Worker answers again), `no_change` (nothing was
pending) and `unverified` (nobody could read the evidence). Treat `unverified` as unknown and look at
production. The result is a report. It never turns the run red, because Music reads its last release
from successful runs.

## Recover

- **A failed Worker deploy** rolls back in the same run, on the first attempt only. If the rollback
  job fails too, do not re-run it. It refuses, because its snapshot is from before that attempt and
  production may serve a later release by now, even of the same commit. Look at what production
  serves, then prepare a new candidate from there.
- **A bad Worker release:** merge a revert and promote it. Migrations are never undone.
- **Music:** prepare with `kind: recovery`. Use `music_action: production` to go back to a commit
  that staging serves, or `drain` to stop Music. A recovery may start from a half-finished release,
  so it skips the check that Cloudflare still serves the baseline.
- **A publication** that made its tag and then failed: prepare again. The version moves on.

A commit older than this process cannot be a candidate.

## Turn promotion on

The signer list, `.github/release-approvers`, is a file on `main`. So is the gate that reads it.
Whoever can merge can replace both. A key therefore proves nothing until a routine merge cannot
touch them. Do these steps in this order, from an account that agents cannot use:

1. Give agents a login without admin rights. Keep an owner-only account with its own second factor.
2. Add `.github/CODEOWNERS` that gives the owner account `.github/`, `scripts/release_candidate.py`,
   `scripts/build_identity.py`, `scripts/digest_resolve.py` and `scripts/script_intake.py`.
3. Add an organization ruleset for `main` that requires a code owner review, dismisses it on a new
   push, and has no bypass, also not for admins. A repository ruleset is not enough, because a
   repository admin can edit it.
4. Give `production`, `production-migrate-apply` and `production-backfill` the owner account as required
   reviewer, without admin bypass. Until then any workflow on `main` can read their secrets without
   calling the gate. Today the first two have only a branch policy.
5. Add a tag ruleset for `v*` that only the release workflow and the owner can pass.
6. Merge the key in its own pull request. The owner compares the fingerprint with the key in hand.
   Delete the `Enrollment` test in `scripts/test_release_workflows.py` in that change.

An independent reviewer then confirms each setting, with a routine account that tries to change the
signer list and fails. The gate refuses software keys and `no-touch-required`. It also refuses a
candidate that was prepared before the signer list or the gate changed. That detects a change. It
does not prevent one.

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

- **Quarantine.** Issue a new Cloudflare token, ownership token and migrator login. Store them only
  in new environments that have the protection of step 4, and point the new workflows at those in a
  reviewed pull request. Then revoke the old values and delete them from the old environments. Old runs find nothing that works.
- **Expiry.** Keep the owner's review on every merge until 30 days after the last run of an old file.
  The required reviewer from step 4 also covers old runs of jobs with an environment in that time.

Publication has no credential of its own. Only the tag ruleset stops an old `release.yml` from
publishing. It does not stop a re-run of only the old `announce_discord` job, which posts with the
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
- When `/readyz` cannot be read, the Worker baseline comes from the newest Deployment record.
- `production-statbot-backfill.yml` changes production data by hand and is not a release. Its required
  reviewer is the shared login, so step 4 covers it too.
- `catalogue-production` only reads, and stays ungated.
