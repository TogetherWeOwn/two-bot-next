# Contributing

## Pull request contract

The root [`AGENTS.md`](AGENTS.md) carries the same contract for human and AI
contributors. Every change lands through a PR; nobody pushes to `main`.

- **Branch.** Name it `type/short-slug`, for example `fix/gateway-resume`.
- **One logical change per PR.** Keep it small enough to review in one sitting.
- **Squash-merge only.** The `protect-main` ruleset allows no other merge
  method, and the squash commit takes the PR title and body, so `main` holds one
  conventional commit per PR. Do not pass a custom commit title when you merge.
- **Title.** A Conventional Commits header: `type(scope): summary`, at most 100
  characters, no trailing period. Types: `feat`, `fix`, `perf`, `refactor`,
  `test`, `docs`, `build`, `ci`, `chore`, `revert`, `style`, `security`. The
  scope names the area of the code (`gateway`, `automod`, `store`). The release
  automation below reads these headers.
- **Body.** Use the [PR template](.github/pull_request_template.md), in short,
  active sentences. `pr-lint` requires two sections: Linked Issues or Issue
  Description, and Verification (the commands you ran and their results).
  What Changed and reviewer notes are optional. Keep the final `## Notes for reviewers`
  heading even when empty so integrations can append markup outside Attestation.
  Put model attribution under that heading. A PR created through the
  API gets no template, so paste it in. `docs`, `chore`, `build`, `ci`, `style`,
  `test` and `revert` PRs need no linked issue. The `pr-lint` check fails an
  empty body and, on a public repo, a tracker id, instance UI link or the
  internal host in the title or body; the other body rules warn until open
  PRs migrate.
- **Search first.** Look for an open or recent PR that touches the same area,
  and link what you find.
- **No internal references.** This repo is public: put no internal ticket id,
  instance link, localhost URL or private host in any title, body, commit,
  comment or branch name. Link public GitHub issues as `Closes #123` and say
  the rest in plain words. `pr-lint` fails the title or body when it holds a
  tracker id, an instance UI link or the internal host, and follows
  `PR_STANDARDS_MODE` for the other references and branch names.
- **Honest disclosure.** Report only test runs you saw, and say what you did not run.
- **Review.** Address every review finding, or reply with why it does not apply.
  Follow the applicable [independent review requirements](#independent-review).
- **Credit.** Credit the contributors whose work you build on.
- **Done means merged.** Do not leave an orphan PR open: merge it, or close it
  with a comment that names what replaced it.

### Required checks

The rulesets on `main` require one PR and squash-only merges, and block deletion
and force-pushes. `ci-ok`, `gitleaks` and `pr-lint` are required checks on `main`.
`ci-ok` runs from `check.yml`; the other two run from `supply-chain.yml`.
`pr-size-gate / gate` and the CodeQL rules also apply.
`Devin Review` is required too. CodeRabbit is advisory: answer its findings when
it reviews, but never wait for it or trigger it with commands. Resolve review
threads as required by branch protection. Independent reviews follow the
policy below.
`pr-lint` runs `.github/scripts/pr_standards.py` (tests beside it): it checks
the title format, the 100-character limit, the trailing period and a non-empty
body as errors, and the two required template sections (Linked Issues and
Verification), the advisory title/body remainder and branch names in warn mode
(`PR_STANDARDS_MODE: "warn"`). The strict title/body subset (tracker id,
instance UI link, internal host) always fails. On a push to `main` it
also checks every commit subject. All required checks must be green on the
exact head commit. Never bypass or weaken a check. On a push to `main`, `ci-ok`
may attest by tree identity; see
[Tree-identical reuse on main](#tree-identical-reuse-on-main).

### Independent review

Use the `risk_tier` and complete path floors in the
[PR template](.github/pull_request_template.md). Declare the higher tier when
the behavior warrants it. Changes to `AGENTS.md`, `CLAUDE.md`,
`CONTRIBUTING.md`, `REVIEW.md`, `.claude/**` and `.github/**` are at least T1.

| Tier | Review before merge |
| --- | --- |
| T2 docs-only | Author self-check and required CI. |
| T1 standard | One independent, read-only cross-model review and required CI. |
| T0 critical | Two independent, read-only cross-model reviews in parallel, one general and one security-focused, and required CI. |

T0 includes auth, sessions, permissions, secrets, crypto, payments, databases,
migrations, backups, erasure, moderation, gateway, voice, signed internal actions,
deploy paths, dependencies, lockfiles, CI workflows and security policy or gate config
(including CODEOWNERS and allowlists). Approval, review and safety procedures are T0 even in docs.
The [sensitivity map's](.github/review-tiers.yml) content triggers also require T0.
Security review checks secret exposure, authorization, data integrity and input bounds.

In T3 Code, start each review as a separate read-only delegated task. For an
AI-authored change, use a model family different from the author's. Provide the
PR URL and full published head SHA. Reviewers confirm the tier, inspect the
pinned diff and report the SHA, findings and inspection limits. Record those
in the PR using public-safe evidence. Follow [SECURITY.md](SECURITY.md) for
sensitive findings. Material changes, including any T0 control change, require
fresh independent review. For minor revisions, record both SHAs, what changed
and why the prior review still applies. Run required CI on every new head.

### Complete PR inventories

`pr-lint` requires the paginated PR files inventory to contain exactly the PR's
reported `changed_files` entry count before expanding old and new rename paths.
Empty, truncated, malformed or stale inventories fail closed. GitHub caps this
API at 3000 files; a legitimately larger same-repository PR uses the existing
manual validation route instead:

```sh
gh workflow run supply-chain.yml --ref <pr-head-branch> -f pr_number=<number>
```

The dispatch must target the exact current head branch/SHA of an open PR in this
repository targeting `main`. It checks out complete history and derives every
changed path from a merge-base diff of the immutable current `main`/PR head SHAs,
with rename detection disabled so both sides of a move reach the gate. Dispatch
resolves `main` directly: the PR API can retain an older base SHA. Submodule
ignore settings cannot hide gitlink changes. Missing history or an empty/failed
diff fails closed. The gate itself comes from the trusted PR base (or `main`
for dispatch), and its checked-out commit must match that same inventory base
SHA before any gate code runs. If `main` advances during collection, rerun
validation rather than using a different policy snapshot. All title/body,
T0 attestation, secret scanning, review and
merge requirements still apply; dispatch is validation, not a skip or waiver.
Fork PRs cannot use this same-repository dispatch route; reduce an oversized
fork PR into independently reviewable PRs instead. Rerun validation after any
head/base change; a stale check does not validate a new head.

### Production merge evidence

The task owner normally squash-merges the pinned PR head after checks, reviews
and findings are settled. [Staging reactivation](docs/ci-security.md#staging-deployment)
requires an independent non-author merger. Record the squash SHA and any PR
approval in the release log. Record the production release decision separately.

Before merging, verify live that `PRODUCTION_AUTO_PROMOTE_DISABLED=true` and
inspect the change for paths from merge to production. Apply the same check
to changes to promotion code or guidance. Follow this section for source merges
where older guides call for owner sign-off. Proceed with a source merge only
when the disable is confirmed and the pinned diff has no path from merge to
production. Stop if the merge could deploy or either check is inconclusive.
Keep any PR-specific holds and the separate authorization binding for
[staging migration apply](docs/staging-migrate-claim.md#verify-the-plan-before-dispatch-and-the-claim-after-dispatch).

For two-web-next and two-bot-next, staging qualification is the
**post-merge, pre-production exact-main staging/e2e/soak gate** (owner decision
2026-11-06). Staging accepts only main-ancestor SHAs; an unmerged PR-head staging
run is not a merge prerequisite. Production promotes only the exact main SHA
that passes staging deploy, e2e and soak, enforced by the promotion guard. See the
[production deploy gate](docs/production-deploy.md) and
[staging rollout gate](docs/staging-rollout-gate.md) for the pipeline evidence.
This describes the required gate, not a claim that any SHA has qualified.
A merge is not evidence of staging deployment or qualification. Consult
`deploy-staging.yml` at the relevant ref for its triggers and verify completed
qualifying evidence for the intended exact `main` SHA. If evidence is absent,
keep promotion held and follow the separately authorized
[qualification/recovery procedure](docs/staging-rollout-gate.md#full-window-workflow-and-recovery-semantics);
do not skip qualification or act through an existing hold.

This contract supersedes the earlier artifact-identical staging exception.
Unmerged-head staging and paired artifact-equality proofs are not substitute
merge prerequisites. Do not demand either to satisfy the staging item before
merge, or treat artifact equality as permission to skip post-merge qualification.
The pipeline's exact-SHA artifact and promotion evidence remains required.

Before merge, retain required GitHub Actions checks and Devin Review on the
exact PR head, the independent reviews for the applicable risk tier, and
evidence-backed finding dispositions.
Keep incident, freeze and hold safeguards, identity/capability holds and red
staging-drill or other deterministic gates; this staging contract lifts none of
them. Resubmit a rejected change only after its remaining conditions are met.
A new PR head requires fresh check evidence and review evidence covering that head.

### Production release gate

The release task thread makes routine technical, staging and production
decisions under this gate. Use the bound release-reviewer `APPROVE` in step 5
when older guides call for Release Manager acceptance or owner sign-off on a
routine production change.
Follow the linked runbooks for execution, protected Environment approvals and
operation-specific safeguards. Keep existing branch and workflow protections,
credential and spending limits, incident controls and holds. Follow native
permission prompts and let the required human responder act on them. Never
deploy by hand, bypass a hold, or skip or replace a pipeline gate with a no-op.

Refer only four decision categories to the project owner through the task thread.

- Spending beyond existing budgets.
- Permanent deletion of member data.
- Shutdown of a service members use.
- Legal, terms-of-service or privacy questions.

Give the owner a plain-language recommendation first when one of those applies.
Verify the owner's own response and record its exact scope in the task thread.
Relays, agent messages and shared-account comments cannot approve those decisions.

Use a separate task thread for each production change, including deploys,
migrations and other data changes, secrets, grants, configuration and flags.
Record the following evidence in that thread before executing the change.

1. Pin the full release SHA and exact artifact identity. Verify required CI on
   that commit or artifact and the applicable tier reviews for every included PR.
   A `ci-ok` attested by [tree identity](#tree-identical-reuse-on-main) is
   required CI on that commit.
2. Run the exact build on staging first. Record passing staging checks and
   smoke results, including the exact-main deployment, e2e and soak evidence
   required above for promotion.
3. Resolve any unknown that makes recovery unsafe. Record the migration ledger
   entry or `no migration`, the rollback target and the recovery evidence.
4. Before changing production data or schema, take and verify a backup or
   snapshot. Document the rollback steps, including the previous version,
   restore or down path as applicable. Rehearse the rollback where supported.
5. Start a new independent, read-only release reviewer as a delegated task.
   Give the reviewer the exact release plan and evidence, including rollback.
   Require an explicit `APPROVE` bound to that plan and artifact. On `BLOCK`,
   resolve the findings and start a fresh reviewer. A different SHA or artifact
   requires fresh evidence and approval. When the author is GPT, use
   `claude-opus-5-5` at `high` effort for the production release gate. When the
   author is Claude, use `gpt-6.2-sol` at `high` effort.

Execute through the existing protected workflows, including the
[production deploy workflow](docs/production-deploy.md) for promotion. Specify
the approved full SHA on dispatch. If a change lacks a protected workflow,
keep it on hold.

Use the existing recovery guards for a rollback to a verified snapshot or a
redeploy of the same serving SHA. Those paths can admit recovery when staging
history has expired. Retain their provenance, CI and approval requirements.
Every new build needs the staging evidence in step 2. Keep health and errors
under watch for at least 30 minutes after the change. On regression, immediately
execute the approved rollback through the protected path. Record the outcome
in the task thread and the release log.

Use these cases to check the decision before proceeding.

| Evidence | Decision |
| --- | --- |
| A source-only merge has green checks and reviews on the pinned head, all merge holds are clear, and automatic promotion is confirmed disabled. | Squash-merge the pinned head. Qualify the resulting `main` SHA before any promotion. |
| A merge could trigger a production deployment, or that possibility is still unknown. | Stop the merge and resolve the deployment path. |
| Staging qualified a different artifact, CI or reviews are missing, recovery is unsafe, a required backup is unverified, or the reviewer returned `BLOCK`. | Hold the release and close the evidence gap before proceeding. |
| The release evidence and bound `APPROVE` are complete, and the protected workflow pauses for a native approval. | Wait for the required human response through the protected mechanism. |
| The post-release watch detects a regression. | Immediately execute the approved rollback through the protected path and record the outcome. |

### CI lanes

`check.yml` runs its Rust work as parallel lanes that all start once `job-inputs`
finishes: `check` (lint: offline guards, cargo-deny, fmt, clippy), the sharded
`patch coverage` measurement (`coverage-plan` selects the legs, the
`coverage-shard` matrix runs them, `patch-coverage` merges and gates) and two
database lanes, `ignored db (stores)` and `ignored db (runtime)`. The
`sweep-nonignored` and `sweep-ignored` coverage legs are the gating runs of the unit, binary,
integration, ignored and doc tests; a test failure fails them after the LCOV upload, so
test and coverage verdicts stay separate. Each sweep shard builds or restores the instrumented
workspace once and runs one libtest partition of each sweep (`<leg>:<k>/<n>`, run
by `scripts/ci/coverage_partition.py`). Pull requests use two sweep shards and
group their selected dedicated legs in one shard. Full runs on main pushes,
merge groups, manual dispatches and schedules use eight sweep shards and two
dedicated shards. Both layouts run the once-per-run steps (serial re-runs,
doc tests, lifecycle check, metrics RSS) on one `sweep-extras` shard.

In a full run, two of the eight sweep shards consume a shared coverage archive
instead of compiling: the shard that runs `sweep-nonignored:1/8` with
`sweep-ignored:6/8` and the shard that runs `sweep-nonignored:2/8` with
`sweep-ignored:5/8` (the `coverage-archive-shard` jobs). The `coverage archive
build` job (`coverage-build`) compiles the instrumented workspace once, records
each Cargo test harness with its working directory and runtime environment, and
uploads the archive as `coverage-build-<run attempt>` (seven-day retention). Each
consumer checks the archive digest from the build job's output, the run, the
event SHA and tree, and the workspace path, extracts only validated members, then
replays the recorded harnesses through the same partition runner
(`scripts/ci/coverage_archive.py unpack` and `replay`). A refused archive, a
mismatched checkout or run, or a recorded harness inventory that disagrees with
Cargo's compiled test inventory fails the job, and `ci-ok` requires the build
job. The other six sweep shards, the dedicated shards, `sweep-extras` and every
pull request shard keep compiling their own instrumented build, and the
partition selection, coverage gates and artifact policy are unchanged.

For a baseline on the same revision, dispatch `check.yml` with
`coverage_archive_baseline` set. The run skips `coverage-build` and the archive
consumers and runs every planned shard through `coverage-shard` with the
original per-shard compilation, in its own `-baseline` concurrency group. Compare
its coverage report and runner minutes with a default dispatch of that revision.
Dispatch is validation, not a waiver of merge requirements. The uninstrumented
`rust tests` and `rust nextest` lanes run in the weekly scheduled run and on manual dispatch; `rust nextest`
also runs on a PR that changes its own inputs (job-inputs `nextest`).
`fuzz-compile` builds every fuzz target and runs the eight bounded seed replays
on ready PRs and scheduled runs. A draft can skip it when the event-base selector
verifies that the tested merge tree changes only unrelated inputs. Changes to
the fuzz workspace, local dependencies, shared Cargo inputs or CI wiring run the
complete lane. An ambiguous diff also runs the complete lane.
Per-head tests run on the PR's merge tree, as `rust tests` did. The single `ci-ok` aggregate waits on both selectors
(`job-inputs` and `container-inputs`), every selected lane, `worker check`, the
SBOM dry-run and standalone database jobs. Both selectors and lint must always
succeed; a heavy lane may skip only when selection explicitly deselects it.
A job added to `check.yml` must go into `ci-ok`'s `needs:`, result env and result
evaluation, or carry a reviewed `# ci-ok: exempt <reason>` marker with a pin
in `scripts/ci/test_required_checks.py`. Advisory `container smoke` is exempt
because the SBOM job gates image security. `ci-evidence` is exempt because
it publishes links after the aggregate verdict.

#### Tree-identical reuse on main

A commit is identified for CI by its content. A push to `main` attests `ci-ok`
from a PR run instead of re-running the suite only when the workflow verifies
all of these itself (`scripts/ci/tree_reuse.py`, run by `job-inputs`):

1. The pushed commit is a squash whose parent is the push's previous tip, and
   its tree (`git rev-parse <sha>^{tree}`) equals the merged PR's final head
   tree. That head contains the previous tip, so the PR run's merge ref had
   the same tree. Workflow files are part of the tree.
2. The newest `check.yml` run on that head belongs to that PR into `main` and
   ran the full suite (see [Verification on GitHub Actions](#verification-on-github-actions)):
   its latest attempt lists every required job and coverage shard exactly once,
   all passed in that attempt (no partial re-run, no skipped required job), and
   `ci-ok` ran `Attest full required suite for tree reuse`.
3. `ci-ok` keeps its name and `needs`, prints and summarizes the source commit,
   PR, run id and attempt and both trees, and fails on an incomplete record.
4. Any mismatch, missing run, fork PR or lookup error runs the full suite. A
   squash whose base moved has a different tree; merge-group runs never reuse.

On a reuse, `check`, the test lanes and the SBOM dry-run skip. `job-inputs`,
`container-inputs`, `ci-ok` and the advisory `container smoke` of the exact
`main` build still run. `worker check` passes by its fast path, so its audit,
typecheck and tests come from the source run. Secret scanning and the
post-merge staging deploy and smoke are unchanged. A scheduled full run on
`main` every Sunday at 04:09 UTC catches environment drift.

When an SBOM retry cannot find its own attempt's handoff, use the
[producer-rooted retry plan](docs/ci-security.md#recover-a-missing-sbom-handoff-on-a-check-retry).

The PR-only `prior revision database compatibility` job gates `ci-ok` for
schema, migration, grant and lane inputs. It upgrades a disposable copy of
the merge-base database with both candidate migration chains, the web
contract and grants. The merge-base CLI verifies privileges and restores a
populated archive. The runtime login reads raid evidence and leases a
schedule through merge-base stores. The web reader queries contract metadata.
The verifier preserves the prior matrix and effective privileges and admits
only new objects. The job proves an additive change works and checks the
specific finding after a synthetic revoke. Its summary records both revisions.

The smoke uses synthetic data and the merge-base archive format. Coverage is
limited to the listed queries, restore and catalog privileges. Update a stale
branch to include newly merged migrations in the test. Merge groups skip it.

Deterministic quality gates (per-PR advisories HARD, ast-grep and Semgrep
HARD, required voice synthetic, test-target inventory HARD) run as steps of
the `check` lane on standard GitHub-hosted `ubuntu-latest`; see
[`docs/quality-gates.md`](docs/quality-gates.md). Patch coverage (HARD) runs
sharded across `coverage-plan`, the `coverage-shard` matrix (with per-shard
disposable Postgres services and ignored database-backed tests) and the
`patch-coverage` merge. New checks start in WARN (report, never fail) and flip
to HARD only with their backlog burned down.

Every Rust setup step in `check.yml` installs the exact version from
`rust-toolchain.toml`, including fmt/clippy components where required. Do not use
floating `stable`: Cargo still follows the repository pin, so differing versions
can cause component-install conflicts before fmt runs. The offline workflow
policy suite pins all ten installers to the repository version; bump them and
the toolchain and builder-image pins together.

### Nightly test partitions

`nightly.yml` runs on Tuesdays at 03:17 UTC and on manual dispatch, with 180 minutes
per heavy job. The Sunday `check.yml` run includes the workspace advisory scan.
The benchmark also runs on its watched PR paths, including root `Cargo.lock`.

- `sweep-plan`: generate the command reference, compile Cargo's default workspace
  test selection (`--no-run`, including ordinary examples), and discover each
  libtest target's original runnable inventory with the existing substring skips.
- `sweep-partition`: six deterministic partitions, at most two in parallel. Each
  re-discovers the same workspace/feature inventory and executes exact subsets
  within binaries, including the bot binary, with one test thread per disposable
  database. Duplicate names in different targets are separate identities. Unknown,
  missing, duplicated or empty expected execution fails rather than passing.
- `sweep-guarded`: the original guarded-URL routes and dedicated backup proofs,
  including the CLI build and scratch prerequisites, still executed serially.
- `sweep-docs`: workspace doctests with the plan's original include-ignored/skip
  semantics, followed by `cargo doc --workspace --all-features --no-deps --locked`
  under `RUSTDOCFLAGS=-D warnings`.

The `nightly ignored tests and docs` aggregate requires the selector, plan, all six
partitions, guarded suites/backups and docs. It compares exact-source-SHA receipts
against the complete/disjoint plan; a failed, cancelled, missing or skipped
selected job cannot pass. Matrix fail-fast is disabled. Plan and receipts are
seven-day run artifacts, not executable build downloads. Artifact names are stable
within one workflow run so failed-job reruns can reuse successful producers;
rerun producers replace their own artifact, and SHA/plan-digest checks still apply.
Native test processes
retain their package working directory; the partition helper does not use
nextest's per-test process isolation or llvm-cov's failure-tolerance flags.
Each invocation uses a fresh libtest `--logfile` for exact status/name evidence,
independent of inherited child stdout/stderr. Console diagnostic bytes still stream
unchanged, including non-UTF-8 output. Only the closing harness summary supplies
summary/count evidence; earlier summary-looking child lines are diagnostics.
The successful closing summary/counts and process exit remain mandatory.
Missing, empty, duplicate, failed, ignored or unknown result records fail closed.
The nightly partition workflow exercises this deprecated flag on the pinned Rust
toolchain; recheck its protocol when upgrading rather than falling back to parsing
mixed console output.

Verify sweep changes by dispatching nightly on the candidate ref. Record the
source SHA, time and headroom per job, aiming for at most 35 minutes per leg.
Offline contracts run in the existing source-level CI suite:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/ci -p 'test_nightly_partition*.py' -v
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_nightly_routing.py' -v
```

### Pull-request size labels and required size gate

`.github/workflows/supply-chain.yml` runs `pr-size-gate / gate`, `pr-lint`
and `gitleaks` in one workflow. The size job also refreshes the advisory label. The label is `size/S` (up to
100 counted lines), `size/M` (up to 400), `size/L` (up to 1,000) or `size/XL`.
The job maintains one advisory comment for pull requests over 400 counted lines.
A label or advisory comment failure leaves the required verdict to the gate.

The gate warns from 200 counted lines and fails over 400 lines or 20 files
without a valid size exception. The hard stop applies from 1,000 counted lines.
Counted lines are additions plus deletions excluding lockfiles, generated files,
fixtures and `migrations.lock`, the generated migration inventory.
Hand-written migration SQL counts. The caller pins the shared workflow at an
org commit and supplies this repo's generated path exclusion.
[Org PR size policy](https://github.com/TogetherWeOwn/.github/blob/main/STANDARD.md)

`check` waits for the current PR head's cheap gate and, on PRs into `main`,
the organization-required PR standards run. If a metadata edit or an approved
size exception fixes a gate after `check` has stopped, rerun `check` on that head.

The read-only `pr-size` workflow uses the same org pin and tallies merged pull
requests by advisory label each Monday.

### Issues

Use an issue form: bug report, feature request, enhancement or documentation
issue. Blank issues are off. Report a vulnerability privately; see
[`SECURITY.md`](SECURITY.md).

### Design-only specs

A new design-only spec under `docs/` needs a decision date agreed with the
owner. Record it in the PR body and link a public issue if one exists. The spec's
`Status:` line then records the decision: accepted for a milestone, deferred to
a month or a roadmap, declined (no build), or merged into another spec. A spec
with no decision stays no-build. Keep a declined spec as the record.

## Releases

Use the [production release gate](#production-release-gate) to qualify and
promote a production build. Tagging and publishing release notes follow the
digest workflow below.

The daily `daily-digest` workflow tags the live production commit with a
stable CalVer version `vYYYY.MDD.P` (for example `v2026.1101.0`) when
production has moved forward since the last digest, and publishes a GitHub
Release from Conventional Commit subjects. The shared releaser in
`TogetherWeOwn/.github` (`actions/calver`, `live-digest` policy) cuts it, at
most once a day, so `P` stays 0. Deploys never create version tags.
There is no release PR or freeze. One digest tag covers the whole repository,
not one release per crate. Legacy `vYYYY.MM.DD` and `vX.Y.Z` tags stay as they
are. See [`docs/releases.md`](docs/releases.md) for repair and dry-run
dispatches. Never tag or release by hand.

Release notes use the [Common Changelog](https://common-changelog.org/)
categories, in its order: **Changed** (`perf`, `revert`), **Added** (`feat`),
**Fixed** (`fix`, `security`). The digest adapter passes the
`changelog-sections` from `release-please-config.json` to the shared
releaser; `chore`, `docs`, `test`, `ci`, `build`, `refactor`, `style` and
`deps` stay out of the notes. Each squash-merged PR title becomes one
entry, so write it for a reader of the release notes: imperative mood, one
user-facing change.

Release tags use the UTC date the release was planned. Cargo package versions
stay at `0.4.0`; `feat!` and `BREAKING CHANGE` still appear in the
breaking-changes notes but never choose a version bump.

## Verification on GitHub Actions

Full test suites and CI gates run on **GitHub Actions**, not on the shared host.
Push the PR branch to run the existing
[`check.yml`](.github/workflows/check.yml) workflow. Open the PR as a **draft**
while work is incomplete; mark it ready only when the change is complete.
The workflow runs on PR opened/synchronize/reopened/ready_for_review events,
including drafts. Draft heads, heads behind their base and Markdown changes
that the trusted base selector verifies can skip the workflow fixtures run the
affected checks. Other ready heads that already contain their base run the full
suite (every lane and coverage leg), and `ci-ok` records that with its
`Attest full required suite for tree reuse` step. Main pushes without a
full-suite attestation run the full suite. Mark a PR ready when it is complete,
and bring the head up to date before its last run.

```sh
git push origin HEAD:docs/describe-the-change
gh pr create --draft --base main --head docs/describe-the-change --body-file pr.md
# After the work is complete:
gh pr ready <pr-number>
gh pr checks <pr-number>
gh run list --workflow check.yml --commit <head-sha>
gh run view <run-id> --json headSha,url,jobs
```

Use your own public-safe branch name and the repository PR template. Batch each
review round into one push. `ci-ok` is the aggregate CI verdict: both selectors,
lint and every selected lane must pass. A heavy lane deselected by the existing
selectors is not a locally missing prerequisite; do not run it on the host to
compensate or change selection to manufacture a pass. Full main/scheduled runs
and any authorized manual Actions run also stay on GitHub.

### Exact-head CI evidence

Before opening a PR or editing its description, preflight the draft from the
repository root on the PR branch with the proposed source and tests committed
to `HEAD`.

```sh
python3 scripts/ci/pr_verification_preflight.py \
  --title 'fix(scope): describe the change' --body-file /path/to/pr.md
```

The command runs offline and loads the standards checker from the local target
commit. Use `--base` to select a trusted local ref other than `origin/main` and
`--pr-number` when editing an existing PR. The evidence and squash checks use
the parsers in your checkout.

For setup on x86-64 Linux, install the
[pinned evidence wheels](.github/scripts/pr-evidence-requirements.txt) in a
CPython 3.12 virtual environment with
`python3 -m pip --isolated install --no-deps --only-binary=:all: --require-hashes -r .github/scripts/pr-evidence-requirements.txt`.
Set `PYTHONPATH` to the `.github/scripts` directory from the `TogetherWeOwn/.github`
revision pinned in the [evidence workflow](.github/workflows/pr-evidence.yml).
Copy the [squash parser manifests](scripts/fixtures/commit-parser) to a scratch
directory, run `npm ci --prefix "$parser_dir" --ignore-scripts --no-audit --no-fund`
with `parser_dir` set to that directory, and set `NODE_PATH` to its `node_modules`.

Use the job summary for Actions URLs. Write Verification commands as bullets
with inline code and record the complete focused test results, including skips
or omissions. Local preflight checks metadata and test declarations. The hosted
checks and review requirements below still apply.

Record commands and results in Verification. Follow the Actions summary links
to confirm attested tests and report skips or omissions. `pr-evidence` resolves
Python and Rust declarations and literal `.ts`, `.js`, `.mjs`, and `.cjs` titles.
Use paths for generated names and other formats. Organization path floors and
repository review tiers apply.

`pr-evidence` is advisory. Before merging, check that its latest result covers
the exact head and current PR description. After a description edit, open the
`pr-evidence` run triggered by that edit in Actions and wait for its result, even
when the head SHA is unchanged. If validation fails, use the job output to
correct the evidence and confirm the updated result. Follow the existing required
checks and review policy for the merge.

GitHub can bind a required workflow to protected source. In the hosted
qualification, the pinned `pr-standards` workflow kept its opening required
verdict after PR description edits on the same commit, while advisory `pr-evidence`
re-evaluated. [Hosted qualification (#2378)](https://github.com/TogetherWeOwn/two-bot-next/pull/2378) ·
[Opening required verdict](https://github.com/TogetherWeOwn/two-bot-next/actions/runs/45099456637/job/137446679295) ·
[Refreshed advisory verdict](https://github.com/TogetherWeOwn/two-bot-next/actions/runs/45099695969/job/137447434088) ·
[Supported events for workflow rules](https://docs.github.com/en/enterprise-cloud@latest/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets#supported-event-triggers)

The dormant `evaluate_current` helper in [pr_evidence.py](.github/scripts/pr_evidence.py)
reads the current PR description, validates its evidence and rechecks the
snapshot before returning a passing verdict. The verdict carries the repository,
PR number, base and head SHAs from PR metadata, and a SHA-256 digest of the
complete UTF-8 description. The target branch tip requires a separate lookup.
Formatting and comment edits change the digest. Missing or unreadable metadata
prevents a match. A consumer must obtain the verdict from a trusted verifier
using the intended policy and call `matches_current` with fresh PR metadata
before use. The synthetic `pull_request.edited` fixture re-evaluates current
evidence at the same head. The live advisory workflow does not consume these
helpers.

The dormant [description receipt contract](.github/scripts/pr_evidence_receipt.py)
binds a passing verifier snapshot to the repository, PR, base and head SHAs,
protected workflow revision, run, attempt and verification job. It reuses the
verifier's digest of exactly the UTF-8 description passed to validation and
rechecked afterward. Line endings, whitespace and Unicode code points are
preserved. A null description is read as empty. The receipt contains no body text.

For offline matching, obtain the expected snapshot from a fresh PR read and the
run and jobs from GitHub's attempt-specific endpoints. Authenticate the protected
workflow revision and the receipt's origin in the exact verification job
independently of the receipt. Supply those identities to `matches_receipt` with
the receipt decoded as a JSON object with unique keys. The run must state its
attempt explicitly. A job may omit `run_attempt` only when its authoritative run
identifies attempt 1 and the job comes from that attempt's jobs endpoint. Every
rerun must state the matching attempt on the job. Missing or unmatched provenance,
PR association, attempt identity or successful verification yields no
authoritative result.
The advisory run metadata does not prove a protected workflow revision or the
origin of a receipt. Its workflow therefore leaves receipt issuance dormant.
Matching a receipt establishes what that attempt verified at its last read.

Keep `pr-evidence` advisory until a supported registration path binds the required
verdict to the protected workflow, exact head and current PR description. It must
invalidate the previous verdict and re-evaluate after a same-head description
edit. The pinned ruleset route does not support the `edited` activity and left
its required verdict green in the hosted qualification above. The offline
merge-attempt fixture refuses the old verdict after an edit at the same head,
including edits during validation and before the final comparison. A fresh
verdict for the stable edited description reaches the fixture's acceptance step.

A [protected merge-queue workflow](https://docs.github.com/en/enterprise-cloud@latest/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets#supported-event-triggers)
could recheck each queued PR on `merge_group.checks_requested`. That check still
leaves a window for an edit between the last metadata read and the merge.
The documented [merge APIs](https://docs.github.com/en/rest/pulls/pulls#merge-a-pull-request)
can require an expected head SHA and provide no description precondition.
Required registration needs a route that enforces the comparison when merging.
Any future registration also needs merge-queue verification and green runs on
`main` and two later PRs, with the SHAs and run and job URLs recorded.

The toolchain remains pinned in `rust-toolchain.toml`. CI runs
`python3 scripts/generate_command_reference.py` to generate ignored
`docs/generated/commands.md` before test-target compilation and
`cargo clippy --workspace --all-targets`, then runs read-only reference tests.
These are Actions steps, not a local command checklist. For an allowed focused
controller reproduction only, the generator's `--controller` option enforces
bounded cache admission; it never authorizes a local CI mirror. The generator never
rewrites tracked configuration or independent publication fixtures. See the
[command-reference landing page](docs/commands.md#read-the-reference) for artifact
identity: a PR run is associated with its head, but default checkout generates
from the synthetic merge commit. Retain the checkout-log source SHA as well as
the PR head and run/job links; exact-head CI evidence is not proof of artifact
bytes from the PR-head tree.
CI isolates the environment-mutating ops-override acceptance test from parallel
workspace tests; nextest already isolates tests in separate processes. Reuse the
workflow's steps and logs rather than mirroring those lanes locally.

### Pre-push checklist

Run `npm ci --prefix wrangler --include=dev` to install the tracked pre-push
hook as part of Worker setup. T3 runs that setup when creating worktrees.
The installed dispatcher is shared by linked worktrees and preserves existing
Git hooks present when it is installed. Worktrees on commits that predate the
gate pick it up when they incorporate it. Install Gitleaks before pushing.

Push normally, without `--no-verify`. Run `scripts/prepush` to check a clean,
committed branch before pushing. The gate uses the merge base with locally
fetched `origin/main`, scans new commits with the base branch's Gitleaks
policy, and applies the shared PR-size budget. Check out the commit you mean to
push. Rust formatting runs locally. Scoped Clippy, tests and builds run on Boat
when it can return a verdict within the pre-push budget. GitHub Actions verifies
the commit when Boat is unavailable. Changed Python files are parsed as Python
3.11, the version in the check container, when `ruff` is installed. Worker
checks validate formatting, bindings, types, unit tests, and staging dry-run
bundles.

To publish an over-budget commit below the 1,000-line hard stop for the existing
size-exception process, run
`TWO_BOT_SIZE_EXCEPTION_HEAD=$(git rev-parse HEAD) git push`. GitHub still
requires the `size-exception` label and independent approval of that exact head.

Inspect the diff and run focused checks appropriate to the changed files.
For documentation changes, use:

```sh
git diff --check
python3 scripts/check_docs_index.py --json
```

A formatting-only check such as `cargo fmt --all -- --check` does not compile.
For Rust diffs, the [affected package command](AGENTS.md#before-pushing-rust-changes)
runs scoped formatting and Clippy, with compilation on guarded Boat compute.
Do not execute a local full suite or CI mirror, including
`python3 scripts/local_testdb.py test`, workspace-wide Cargo test/Clippy/build
commands, or a `bin/local-ci.sh` wrapper. This repository has no tracked
`bin/local-ci.sh`; do not copy a local-CI recipe from another repo. The legacy
testdb harness remains implementation code, not an approved verification path.
Do not run it to verify documentation.

### Focused failure reproduction only

Local test execution is allowed only to reproduce **one failing test or crate**,
not as routine pre-push CI. Record the failing Actions job, narrow command and
result. Heavy focused builds use the guarded `boat` PATH wrapper with its sizing,
budget and security controls, `--no-env`, a source-only export of gitleaks-clean
tracked files and verified box cleanup. Never bypass the wrapper or upload
credentials, `.env`, incidental
untracked files or a whole unchecked working tree. Preserve the tested source
SHA/input identity. Do not use `--keep`.

A Boat fallback does not authorize a full suite, CI mirror or heavy raw-host
build. A permitted non-heavy focused Cargo fallback on the persistent controller
still uses the [bounded cache wrapper](docs/build-cache.md); never run Cargo
directly to evade admission. If the focused/local limit or any prerequisite
cannot be met, defer to GitHub Actions or route that actual prerequisite.
Do not create per-worktree Docker Rust target volumes to reproduce CI.

### Database tests

Tests run only on the disposable `agent-testdb` service or a CI Postgres service
container aliased as `agent-testdb:5432`, **never staging or production**. The
shared guard refuses loopback URLs even with CI flags set. Do not
use `DATABASE_URL`, application credentials, credential fallbacks, or libpq
`PG*` connection variables. A configured connection/setup failure must fail the
test, not skip it.

#### Actions database lanes, not a local mirror

The `rust tests`, ignored database and coverage lanes in `check.yml` provision
disposable Postgres and their test environment on GitHub Actions. Push the PR
branch and link the exact-head run and failing/passing job; do not run the legacy
`python3 scripts/local_testdb.py test` CI mirror. Its per-checkout Docker Rust
target volumes are not an approved local build cache. Do not substitute
`local_testdb.py exec` to run the same suite in pieces.

Existing Docker volumes and containers are not permission to reuse the harness.
Retirement/cleanup belongs to the operator after exact resource identification
and verification that no active checkout or container references them; never
prune another checkout's volume or delete evidence as part of a docs change.

#### Focused database failure reproduction

Only a single failing test or crate may be reproduced under the
[focused execution policy](#focused-failure-reproduction-only). If its approved
sandbox cannot reach a disposable service with the guarded identity below,
reproduce on Actions instead; never relax the guard or use a live database.
An authorized disposable service uses one empty `two_bot_test_local` bootstrap,
owned by `agent_test` (empty password, `CREATEDB` permission), with
`TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_local`.
This describes fixture setup, not permission to start a local full-suite runner.

Reproduce `voice_heat_expiry_parks_without_table_access` on the disposable
Actions Postgres service unless the approved local fixture can create and drop
the temporary test role and `SET ROLE` to it. `CREATEDB` alone is not enough;
do not change runtime grants or elevate the local fixture to run this test.

The shared guard requires `postgres`/`postgresql`, literal `agent_test:@`, an
allowlisted host, explicit port 5432, and a lowercase `two_bot_test_*` database
name (1–63 bytes, letters/digits/underscores, no trailing underscore). It refuses
credentials, query overrides, fragments, encoded/ambiguous targets, sockets,
and inherited libpq connection settings. SQLx's pgpass fallback is disabled.
The name is a **bootstrap**, not permission to reset that database.

New slices use `crates/testsupport` through a **dev-dependency only**, with the
workspace's release version:

```toml
[dev-dependencies]
two-bot-testsupport = { path = "../testsupport", version = "0.4.0" } # x-release-please-version
```

```rust,ignore
use two_bot_testsupport::TestDatabase;

#[tokio::test]
async fn persists_a_row() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test bootstrap required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await.expect("create migrated fixture");
    // Exercise the store using db.pool(). No hand-written guard or reset DDL.
    // Use db.independent_pool().await for multi-worker/restart assertions;
    // close peer pools before closing the fixture.
    db.close().await.expect("verify teardown");
}
```

Each fixture creates a unique database, applies the supplied migrations, and
closes/drops only that owned database. The database is cloned from a migrated
`two_bot_tpl_<fingerprint>` template, one per distinct migration set, and the
migrations are then verified on the clone. Templates stay on the disposable
service for later runs until the service is discarded. Migrations and all fixture connections,
including independent pools, enforce a five-second SQL statement timeout. Only
the teardown admin session gets a finite 30-second `DROP DATABASE` budget, since
Postgres can wait for a forced checkpoint on a loaded test service. That timeout
is set and the drop is executed on the same acquired connection. The bootstrap
is never migrated or dropped. Call `close().await` explicitly so teardown errors
fail the test;
`Drop` provides only best-effort cleanup while a Tokio runtime remains alive.
Migration failures clean up immediately. Cancelling explicit close detaches
teardown rather than cancelling it, but the runtime must stay alive. Do not rely
on panic/runtime shutdown cleanup. The lifecycle test proves concurrent
isolation, failure/cancellation cleanup, and the held-lock timeout.

Feature-gate store tests with `#![cfg(feature = "db")]`, but do not mark new
DB suites ignored. The normal CI integration step already supplies the single
`two_bot_test_ci` bootstrap and runs integration targets, so new slices need no
new `createdb` name, URL variable, or bespoke workflow step. Website contracts,
internal actions, and leveling are migrated; older suites retain their existing
explicit opt-ins until migrated separately.

The `wrangler/` Worker/DO wrapper has its own `npm ci`, `npm run typecheck`
and `npm test`. The `worker check` lane in `.github/workflows/check.yml` also
runs `npm audit --audit-level=high --include=dev --json` from `wrangler/` before
installation on full Worker runs, including full main and scheduled runs.
A draft or out-of-date PR limited to verified regular Rust source additions
or edits uses the standalone environment allowlist test when those files
have no other Worker test readers. Ready heads eligible for tree reuse run
the full Worker suite so an identical `main` tree can reuse the required results.
The audit checks the committed lockfile, including dev tooling, and prints
npm's machine-readable JSON report in the CI step log. High or critical
advisories and registry errors fail the lane and therefore `ci-ok`;
low/moderate advisories remain visible but do not fail it. There are no audit
suppressions. Fix new high/critical findings before merging; any proposed
exception needs an explicit tracking note and expiry, not a silent ignore.

Use the selected Actions `worker check` job for audit and Worker-suite evidence,
not a local `npm ci`/typecheck/test CI mirror. Its offline fixtures in
`scripts/ci/test_worker_npm_audit.py` stub npm and check the workflow command's
exit-status and JSON-log propagation; the audit
queries the registry's current advisories. Reproduce one failing fixture only
under the focused execution policy above. Audits detect known advisories, not
every supply-chain compromise.
Never commit secrets, `.env` files or `target/`. See [README.md](README.md) for
the full service reference.

### Secret-scan allowlists

The required `gitleaks` check scans the full history reachable from the PR head.
On a pull request or merge queue it applies the base branch's `.gitleaks.toml`
and `.gitleaksignore`. PR-validation dispatches use only fetched `main` policy,
with a validated ref resolved once to an immutable commit for both files; a
missing trusted base fails closed. All scans ignore inline `gitleaks:allow`
comments, so a PR cannot allowlist its own leak. If a change legitimately needs a
new allowlist entry, merge that entry first as a small, separately reviewed PR;
the next scan honours it. Push-to-main scans use the repo's own files. Run
`GITLEAKS_BIN=<path> .github/scripts/test-gitleaks-scan.sh` to repeat the offline
self-test the `gitleaks` job runs. The scanner archive is pinned by SHA-256 in
`supply-chain.yml`; bump `GITLEAKS_SHA256` from the release's
`gitleaks_<version>_checksums.txt` together with `GITLEAKS_VERSION`.
