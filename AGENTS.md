# AGENTS.md

Guidance for every contributor to `two-bot-next`, human or AI. This repo is
public and holds the Together We Own Discord bot, written in Rust. It runs as
one always-on container with a live Discord gateway, a shared Postgres
database and signed internal actions. A mistake here can moderate real
members, leak a token, or corrupt shared data, so keep each change small,
tested and reviewable.

## Production facts

Ground truth for measuring, optimizing or changing infra in this repo. Read this before any climb, cost/perf work or deploy change. Each fact cites the file and line on `main` it comes from; `t3-prodfacts` (server, hourly + before every climb/codepass) fails when a cited snippet no longer matches. If you change a cited config, update the fact in the same PR.

- **Hosting/runtime:** the Rust bot runs as a single always-on Cloudflare Container (`lite`, max 1 instance, ENAM/US) behind a Worker + Durable Object wrapper (`wrangler/src/index.ts`). [`wrangler/wrangler.toml:1`] `one always-on Container behind a` [`wrangler/wrangler.toml:209`] `instance_type = "lite"` [`wrangler/wrangler.toml:210`] `max_instances = 1` [`wrangler/wrangler.toml:213`] `regions = ["ENAM"]`
- **Image:** the container is the root `Dockerfile` (cargo release build, distroless runtime). [`wrangler/wrangler.toml:210`] `image = "../Dockerfile"` [`Dockerfile:57`] `RUN cargo rustc --release --locked --package two-bot --bin two-bot` [`Dockerfile:87`] `FROM gcr.io/distroless/base-nossl-debian13:nonroot`
- **Database:** production is PostgreSQL on PlanetScale (`two_bot`, AWS us-east-1), reached directly by sqlx from the container through the `DATABASE_URL` Worker secret (no Hyperdrive). [`.github/workflows/production-migrate.yml:6`] `PlanetScale main` [`wrangler/wrangler.toml:51`] `AWS us-east-1` [`wrangler/wrangler.toml:4`] `Secrets (DISCORD_TOKEN, DATABASE_URL) are set as Worker secrets` [`crates/sqlx/Cargo.toml:19`] `"postgres",`
- **Shared DB:** the bot and two-web-next share a database contract, so bot schema changes can affect the website. Both environments use PlanetScale Postgres. [`README.md:46`] `PlanetScale in production and staging` [`README.md:46`] `the bot and two-web-next use the shared database` [`docs/staging-rollout-gate.md:918`] `pg.psdb.cloud`
- **No D1/KV/R2/Hyperdrive:** the Worker declares none of these; the Durable Object's SQLite storage holds the wrapper's operational state (readiness, metrics-alert records, ownership fence and staging lifecycle), not member data; treat it as state, not scratch. [`wrangler/src/index.ts:461`] `const READINESS_KEY = "two-bot:readiness";` [`wrangler/wrangler.toml`] !`d1_databases` [`wrangler/wrangler.toml`] !`kv_namespaces` [`wrangler/wrangler.toml`] !`r2_buckets` [`wrangler/wrangler.toml`] !`[[hyperdrive]]` [`wrangler/wrangler.toml:222`] `storage = "sqlite"`
- **Redirect DB:** the go.two.gg redirect's optional `REDIRECT_DB` Hyperdrive is not declared in the checked-in config; when the binding is absent at runtime the Worker serves redirects from the `REDIRECT_MAPPINGS_JSON` snapshot. [`wrangler/wrangler.toml:66`] `created by the Operator, not declared here yet` [`wrangler/src/redirect-store.ts:13`] `Unbound, the Worker serves from`
- **Where costs come from:** the container is billed for instance-hours around the clock, because the Durable Object keepalive never lets it sleep; database load comes from the bot's PostgreSQL traffic (no billing data is cited here). [`wrangler/wrangler.toml:79`] `never lets the instance sleep` [`wrangler/wrangler.toml:232`] `KEEPALIVE_SECONDS = "60"`
- **Deploy path:** `deploy-production.yml` runs when `deploy-staging` or `check` completes successfully on main, on a daily schedule, or by manual dispatch. When enabled, automatic promotion selects the latest successful staging commit after a 30-minute soak. A manual dispatch with an empty SHA also selects the latest successful staging commit. A manual deploy with an explicit SHA or a rollback selects its own target. The workflow applies the relevant schema, role and regression gates and renders the production config from `wrangler/wrangler.toml`. [`wrangler/wrangler.toml:85`] `Staging deploys by manual dispatch of deploy-staging.yml.` [`wrangler/wrangler.toml:87`] `verified staging builds automatically` [`.github/workflows/deploy-production.yml:61`] `workflows: [deploy-staging, check]` [`.github/workflows/deploy-production.yml:11`] `the commit of the latest successful deploy-staging` [`.github/workflows/deploy-production.yml:13`] `after a 30-minute soak past the staging-green time` [`.github/workflows/deploy-production.yml:68`] `cron: "42 7 * * *"` [`.github/workflows/deploy-production.yml:1933`] `--config wrangler.toml --out "$config"`
- **Environments:** `[env.staging]` (guild TWO Staging) and `[env.production]` (guild TogetherWeOwn) each repeat the full Container/DO wiring; staging deploys only by manual dispatch. [`wrangler/wrangler.toml:142`] `TWO_GUILD_NAME = "TWO Staging"` [`wrangler/wrangler.toml:233`] `TWO_GUILD_NAME = "TogetherWeOwn"` [`.github/workflows/deploy-staging.yml:8`] `Runs only on workflow_dispatch`

## Read first

1. [`CONTRIBUTING.md`](CONTRIBUTING.md): commits, releases, local checks and database tests.
2. [`README.md`](README.md): architecture, status and operator references.
3. [`.github/pull_request_template.md`](.github/pull_request_template.md): the PR body; Linked Issues and Verification are required, the rest is optional.
4. [`SECURITY.md`](SECURITY.md): private vulnerability reporting and secret handling.
5. [`CONSTRAINTS.md`](CONSTRAINTS.md): the quality bar. Read it before writing code. Do not weaken it to make a change pass.

## Resume from the repo alone

Durable product and engineering knowledge lives in the repo. To resume
work without any external tracker, read in this order:
[`docs/handoff.md`](docs/handoff.md) (dated snapshot, checks, next
step), [`docs/plans/current-state-2026-11.md`](docs/plans/current-state-2026-11.md)
(approved vs deferred scope), [`docs/adr/0002-m2-m3-sequencing.md`](docs/adr/0002-m2-m3-sequencing.md)
and [`docs/adr/0003-m3-deferred.md`](docs/adr/0003-m3-deferred.md)
(material decisions). Accepted specs live flat in `docs/`; deploy and
rollback procedures live in `docs/production-deploy.md` and
`docs/runbook.md`. Specs, plans and decisions change in the same PR as
the work they describe.

Browse the [documentation map](docs/README.md) before searching individual guides.
When adding a doc, add its purpose/link there; run `python3 scripts/check_docs_index.py --json`.
The index merges with union (`.gitattributes`); after rebasing a docs change, run `python3 scripts/check_docs_index.py --dedupe --json` and repair any rows it still reports instead of hand-merging the index.
Union is a local merge/rebase aid, not proof of GitHub mergeability: GitHub
can still report an index conflict when local `git merge-tree` is clean.
Check GitHub's mergeability;
resolve a reported conflict locally, run the dedupe checker above and repair
its remaining findings, then push the resolution before expecting GitHub to merge.

## Pull request contract

- Work on a branch and open a PR. Never push to `main`.
- Branch names look like `type/short-slug`, for example `fix/gateway-resume`.
- Merges are squash-only. The squash commit takes the PR title and body.
- The PR title is a Conventional Commits header: `type(scope): summary`, at most
  100 characters, no trailing period. Types: `feat`, `fix`, `perf`, `refactor`,
  `test`, `docs`, `build`, `ci`, `chore`, `revert`, `style`, `security`. Release
  automation reads these headers, so write them for the changelog.
- Use the PR template, in short, active sentences. Required: Linked Issues or
  Issue Description, and Verification (commands run and their results). What
  Changed and Notes for reviewers are optional.
- PRs follow the org contract in `TogetherWeOwn/.github` CONTRIBUTING + this repo's overrides; use this repo's PR template, which replaces the org template; its Attestation section is mandatory.
- Keep references public-safe. Put no secret, token, private URL or internal
  tracker ID (`TOG-`, `PAP-`) in any title, body, commit, comment or branch name.
  Link public GitHub issues as `Closes #123`.
- Disclose the tests honestly in Verification. Report only runs you saw. Say what
  you did not run.
- Address every review finding, or reply with why it does not apply.
- Credit the contributors whose work you build on.
- Done means merged. Do not leave an orphan PR open: merge it, or close it with a
  comment that names what replaced it.
- Never bypass a required check, a ruleset or a failing test.

### Review replies

Reply in the finding's own thread. Before posting, inspect the raw Markdown
and confirm its first line is `Fixed in <commit sha>`, `Rejected: <proof>` or
`Duplicate of <link>`. Put any model attribution after a blank line below that
first line. The required `pr-standards` check counts the first line of Devin
Review replies. Follow the [organization's review reply rules](https://github.com/TogetherWeOwn/.github/blob/main/CONTRIBUTING.md#4-reviews).

Copy the body from the appropriate example and replace the sample SHA, proof,
model and account with the real values.

```markdown
Fixed in 1a2b3c4

> [!NOTE]
> 🤖 **<model> responding on behalf of <account>**

The parser now rejects an empty field before saving it.
```

```markdown
Rejected: src/example.rs:42 already rejects the empty field before saving it.

> [!NOTE]
> 🤖 **<model> responding on behalf of <account>**
```

## T3 Code workflow

The lead manages the queue, dependencies and up to four active task threads per project.
Each owns one PR through merge. Continue its published branch and use the T3 PR watch.
Report verification and the squash SHA, then settle.

Follow the [risk tiers](CONTRIBUTING.md#independent-review). Standard changes need one independent
cross-model review. Critical changes need two in parallel, including security. Resolve findings on the published head.

New T3 threads inherit the project default. The owner chooses a harness that offers the model.
Prefer `gpt-6.2-sol` for implementation and `claude-opus-5-5` for design. Whenever
using Opus, select exactly `claude-opus-5-5` and specify `medium` effort explicitly
unless the brief gives a reason for `high` or `xhigh`. Sol defaults to `high`, with
`xhigh` only when the brief justifies it. Never use `max`, `ultra` or `ultrathink`.
Use these model and effort rules in task and review briefs. Keep model and effort
selection out of harness files and hooks.

In commands you run, never use `rm -f`, `rm -rf` or `rm --force`, including in `trap` cleanups and `bash -lc` strings.
Use `rm -r -- "$dir"` for a directory and `rm -- "$file"` for a file.

## Test and build commands

Full test suites and CI gates run on **GitHub Actions**, not the shared host.
Push the PR branch and open a **draft PR** while incomplete; mark it ready only
when the work is complete. The existing `.github/workflows/check.yml` owns
`ci-ok`, including both selectors, lint and every selected test/build lane.
Keep all required checks, security, native review and release gates unchanged.
See [`CONTRIBUTING.md`](CONTRIBUTING.md#verification-on-github-actions) for the
push/check workflow and exact-head evidence requirements.

Before pushing docs, run focused static checks such as `git diff --check` and
`python3 scripts/check_docs_index.py --json`. Never run a local full-suite or
CI-mirror command: `python3 scripts/local_testdb.py test`, workspace-wide Cargo
test/Clippy/build, Worker CI sequences, or a `bin/local-ci.sh` recipe. There is
no tracked `bin/local-ci.sh` in this repo. Splitting a suite into local commands
does not make it focused.

Local execution is allowed only to reproduce one failing test or crate. Heavy
focused builds use the guarded `boat` PATH wrapper, its sizing/budget/security
controls, `--no-env`, a source-only export and verified cleanup; never bypass it.
Boat fallback never authorizes a full suite/CI mirror or heavy raw-host build.
If the focused/local limit cannot be met, use Actions or route the actual
prerequisite. The bounded cache rules below still govern permitted non-heavy
focused controller Cargo fallback.

CI runs `python3 scripts/generate_command_reference.py` to generate ignored
`docs/generated/commands.md` before test-target compilation and
`cargo clippy --workspace --all-targets`; these are Actions steps, not local
pre-push commands. For an allowed focused controller reproduction only, the
generator's `--controller` option enforces bounded cache admission, not permission
to mirror CI. [`docs/commands.md`](docs/commands.md) links the artifacts. The generator never
rewrites tracked configuration or independent publication fixtures. Database
tests use only disposable test services, never staging or production; retain
all guards in [`CONTRIBUTING.md`](CONTRIBUTING.md#database-tests).

Record the full PR head SHA and matching Actions run/job URLs in task evidence.
Keep focused reproduction transcripts. Normally the task owner squash-merges the
pinned head after checks and reviews pass. Verify automatic promotion is disabled
and the merge cannot deploy production. Stop if either check is inconclusive.

Handle production changes in their own task thread under the
[production release gate](CONTRIBUTING.md#production-release-gate). Record exact
artifact identity, green CI and tier reviews, staging checks and smoke, recovery
evidence and a fresh independent `APPROVE`. Use the protected workflow, watch
health and errors for at least 30 minutes, and roll back immediately on regression.
The task thread makes routine release decisions and honors native permission prompts.
Refer only spending beyond existing budgets, permanent deletion of member data,
shutdown of a service members use, and legal, terms-of-service or privacy decisions
to the owner.

## Modern web platform guidance

Use Modern Web Guidance before editing browser-facing HTML, CSS, or client-side
JavaScript and TypeScript. This includes the existing [Worker ops dashboard](wrangler/src/ops-dashboard.ts)
and any new dashboard. The Rust bot, backend Worker routes, SQL, and scripts
are outside this guidance when they do not change browser-facing code.

1. Use the `modern-web-guidance` skill through an installed or version-pinned CLI.
   Use official platform documentation when either the skill or a direct CLI
   invocation would fetch or execute an unpinned package.
   For an installed CLI, run `DISABLE_TELEMETRY=1 modern-web-guidance search "<2-5 word capability>"`,
   then `DISABLE_TELEMETRY=1 modern-web-guidance retrieve "<id>"`.
   Search one capability at a time (for example `"light dismiss dialog"`), without framework or app names.
2. Apply only the retrieved guidance that fits the task. Keep existing behavior, copy, design tokens and
   the stack the route already uses; record any guide you followed in the PR body.
3. The guidance never overrides [CONSTRAINTS.md](CONSTRAINTS.md), this file, or a project decision. If they
   conflict, follow the project and note the conflict in the PR.

## Definition of done

- The behavior matches the request.
- Relevant tests pass in GitHub Actions, with exact-head run/job links recorded.
- Any permitted focused reproduction and checks not run are disclosed.
- CI is green on the exact head commit. On `main`, a `ci-ok` attested by tree
  identity counts as green on that commit
  ([Tree-identical reuse on main](CONTRIBUTING.md#tree-identical-reuse-on-main)).
- Required review evidence covers that same head under the [review policy](CONTRIBUTING.md#independent-review).
- The PR is squash-merged.
- The docs the change makes stale are updated.

## Controller builds

Only for a permitted non-heavy focused failure reproduction/fallback on the
persistent build controller, run Cargo through
`python3 scripts/cargo_cache.py run -- <check|test|clippy|build> ...` from your own
isolated workspace. Pick one failing test or crate, never the full workspace.
This cache wrapper is not an alternative location for CI or heavy builds.
The wrapper supplies offline/locked mode, lean dev/test settings and one of two
independent cache leases. See [the build-cache runbook](docs/build-cache.md).

Do not create a per-worktree `target/` or an external/container `/tmp` Cargo target,
point Cargo at the old unbounded shared cache, change agent environments/rosters,
or evade a busy/refused/missing pool by running Cargo directly. The wrapper places
cooperative temporary output in quota-covered lease scratch, not container `/tmp`.
Run permitted focused commands in the foreground with a timeout covering the
command; read the result in the same run. Interrupted partial output stays in
the slot and counts against its budget. A missing pool/quota/scratch-coverage
receipt needs an operator to complete rollout. Use safe retention or resume when
capacity is available if the pool is full. Agents must not
clear crash sentinels, delete host caches, mount filesystems or restart services.

`cargo fmt --all -- --check` does not compile and can run directly. Cache
regressions are offline Python fixtures run by Actions. Reproduce only a failing
fixture locally, not the fixture suite as a CI mirror.

Ephemeral hosted CI and Docker image builds keep their existing Cargo commands.
Do not use production/staging databases for tests; use only authorized test
containers/CI services. Source, evidence, active/shared workspaces, backups and
incident-preservation archives are never build-cache retention candidates.
