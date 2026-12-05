# AGENTS.md

Together We Own runs this public Rust Discord bot with a live gateway, a shared
Postgres database and signed internal actions. Read [CONSTRAINTS.md](CONSTRAINTS.md)
before editing and follow [SECURITY.md](SECURITY.md) for credentials and private
vulnerability reporting.

## Find context

- Use the [docs map](docs/README.md) and [architecture](README.md#architecture) to
  find the sections your task needs. For a handoff, start at [the repo snapshot](docs/handoff.md).
- Search for the symbol or heading before reading a large file. Reuse earlier
  excerpts while the file is unchanged. For CI, read the failed job and the
  relevant diagnostic lines, and use the T3 PR watch for status changes.
- Index new docs in `docs/README.md`. Run `git diff --check` and
  `python3 scripts/check_docs_index.py --json` for docs changes. After rebasing a
  docs change, use `python3 scripts/check_docs_index.py --dedupe --json` and
  verify GitHub reports the PR mergeable even if local `git merge-tree` is clean.

## Production facts

Read before cost, performance or deploy work. `t3-prodfacts` checks the citations
against `main`. Update a fact in the same PR as its cited config.

- One always-on Cloudflare Container (`lite`, ENAM/US) behind a Worker and Durable Object. [`wrangler/wrangler.toml:1`] `one always-on Container behind a` [`wrangler/wrangler.toml:212`] `instance_type = "lite"` [`wrangler/wrangler.toml:213`] `max_instances = 1` [`wrangler/wrangler.toml:216`] `regions = ["ENAM"]`
- The root Dockerfile builds the release bot for a distroless runtime. [`wrangler/wrangler.toml:210`] `image = "../Dockerfile"` [`Dockerfile:57`] `RUN cargo rustc --release --locked --package two-bot --bin two-bot` [`Dockerfile:87`] `FROM gcr.io/distroless/base-nossl-debian13:nonroot`
- The container reaches PlanetScale Postgres (`two_bot`, AWS us-east-1) directly via sqlx and the `DATABASE_URL` Worker secret. [`.github/workflows/production-migrate.yml:6`] `PlanetScale main` [`wrangler/wrangler.toml:51`] `AWS us-east-1` [`wrangler/wrangler.toml:4`] `Secrets (DISCORD_TOKEN, DATABASE_URL) are set as Worker secrets` [`crates/sqlx/Cargo.toml:19`] `"postgres",`
- Staging and production use PlanetScale Postgres. The bot shares its schema contract with two-web-next. [`README.md:46`] `PlanetScale in production and staging` [`README.md:46`] `the bot and two-web-next use the shared database` [`docs/staging-rollout-gate.md:924`] `pg.psdb.cloud`
- The Worker declares no D1, KV, R2 or Hyperdrive. Durable Object SQLite holds operational state, including readiness, alerts, the ownership fence and staging lifecycle. Preserve it. [`wrangler/src/index.ts:466`] `const READINESS_KEY = "two-bot:readiness";` [`wrangler/wrangler.toml`] !`d1_databases` [`wrangler/wrangler.toml`] !`kv_namespaces` [`wrangler/wrangler.toml`] !`r2_buckets` [`wrangler/wrangler.toml`] !`[[hyperdrive]]` [`wrangler/wrangler.toml:225`] `storage = "sqlite"`
- `go.two.gg` uses the `REDIRECT_MAPPINGS_JSON` snapshot when the optional `REDIRECT_DB` Hyperdrive binding is absent. [`wrangler/wrangler.toml:66`] `created by the Operator, not declared here yet` [`wrangler/src/redirect-store.ts:13`] `Unbound, the Worker serves from`
- Keepalive keeps the container running and billed around the clock. Bot traffic drives Postgres load. [`wrangler/wrangler.toml:79`] `never lets the instance sleep` [`wrangler/wrangler.toml:235`] `KEEPALIVE_SECONDS = "60"`
- Staging verifies the tested runtime archive for current sources. Production deploy triggers on staging completion on main, a daily schedule or dispatch. Automatic promotion and blank-SHA dispatch select the latest successful staging commit. Automatic promotion requires a 30-minute soak. Explicit SHAs and rollback select their own target. The workflow applies schema, role and regression gates and renders the Worker config. [`wrangler/wrangler.toml:85`] `Staging deploys by manual dispatch of deploy-staging.yml.` [`wrangler/wrangler.toml:87`] `verified staging builds automatically` [`.github/workflows/check.yml:3598`] `Publish tested main runtime image` [`.github/workflows/deploy-staging.yml:424`] `Admit the tested main CI runtime archive` [`.github/workflows/deploy-production.yml:60`] `workflows: [deploy-staging]` [`.github/workflows/deploy-production.yml:10`] `the commit of the latest successful deploy-staging` [`.github/workflows/deploy-production.yml:12`] `after a 30-minute soak past the staging-green time` [`.github/workflows/deploy-production.yml:67`] `cron: "42 7 * * *"` [`.github/workflows/deploy-production.yml:1995`] `--config wrangler.toml --out "$config"`
- Staging (TWO Staging) and production (TogetherWeOwn) each define the Container and Durable Object. Staging deploys by dispatch. [`wrangler/wrangler.toml:142`] `TWO_GUILD_NAME = "TWO Staging"` [`wrangler/wrangler.toml:236`] `TWO_GUILD_NAME = "TogetherWeOwn"` [`.github/workflows/deploy-staging.yml:8`] `Runs only on workflow_dispatch`

## Pull requests

- Follow [the PR contract](CONTRIBUTING.md#pull-request-contract) and
  [template](.github/pull_request_template.md), including Attestation. Use a
  `type/short-slug` branch, a conventional title and public-safe references.
  Open a draft while incomplete. Never push to `main` or bypass a required check.
- Follow [risk-tier review](CONTRIBUTING.md#independent-review) on the published
  head. Standard changes require one independent cross-model review. Critical
  changes require two in parallel, including security. Address every finding.
- Record the full head SHA, matching Actions run and job links, and checks not run.
  Squash-merge the approved head after required checks pass and report the squash
  SHA before settling. [Production merge evidence](CONTRIBUTING.md#production-merge-evidence)
  requires live confirmation that automatic promotion is disabled and the merge
  cannot deploy production. Stop if either check is inconclusive.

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

## T3 Code

Continue the thread’s published branch and use the T3 PR watch. End the turn
after pushing and resume on a check or review update. Use the project model
defaults. For Opus, select `claude-opus-5-5` at `medium` effort unless the
brief justifies `high` or `xhigh`. Sol defaults to `high`. Never select `max`,
`ultra` or `ultrathink`, or put model overrides in harness files or hooks.
For cleanup use `rm -r -- "$dir"` or `rm -- "$file"` without force flags.

## Before pushing Rust changes

T3 worktree setup installs the tracked pre-push hook. Use ordinary Git pushes
so the hook runs. `scripts/prepush` checks the committed branch on demand.

Run `python3 scripts/check_affected_rust.py` after committing and before pushing.
It checks formatting and Clippy for packages affected by the diff from
`origin/main`. Use `--base REF` for another base, `--plan` to see the packages,
or `--fmt-only` while editing. Clippy compiles affected test targets on guarded
Boat compute from committed source. Actions runs tests and full workspace
checks. When Boat is unavailable, use Actions.

## Verification

- Run full suites and CI gates on [GitHub Actions](CONTRIBUTING.md#verification-on-github-actions).
  `ci-ok` remains the aggregate verdict, including tree reuse on `main`.
  Never mirror CI locally, including `local_testdb.py test` or workspace Cargo
  test, Clippy or build. `cargo fmt --all -- --check` is a static check.
- [Reproduce one failing test or crate](CONTRIBUTING.md#focused-failure-reproduction-only).
  Heavy focused work uses guarded `boat` with a clean source-only export,
  `--no-env` and verified cleanup. Keep the failing job and reproduction evidence.
- For a permitted non-heavy controller reproduction, use
  `python3 scripts/cargo_cache.py run -- <check|test|clippy|build> ...` from an
  isolated workspace, in the foreground with a timeout. Follow the [cache runbook](docs/build-cache.md#local-builds).
  A refused lease means use Actions or address the prerequisite. Never bypass it
  with another target directory, clear sentinels, delete caches or restart services.
- CI runs `python3 scripts/generate_command_reference.py` before compiling test
  targets and `cargo clippy --workspace --all-targets`. Use `--controller` only
  for an allowed focused controller reproduction. Use only disposable test
  services for [database tests](CONTRIBUTING.md#database-tests).
- The controller Cargo wrapper and nextest default to compact results. Set
  `CARGO_TERM_QUIET=false` for named Cargo test output, or pass nextest `--status-level pass`.

## Production and browser work

- Handle production changes in a dedicated thread under the
  [release gate](CONTRIBUTING.md#production-release-gate). Record exact artifact,
  CI and review evidence, staging smoke, recovery proof and a fresh independent
  `APPROVE`. Use the protected workflow, watch health and errors for at least 30
  minutes and roll back on regression. Escalate spending beyond budget, permanent
  member-data deletion, shutdown of a service members use, and legal, privacy or
  terms-of-service decisions to the owner.
- Before editing browser-facing HTML, CSS or JS/TS, including the Worker ops
  dashboard, use the `modern-web-guidance` skill. Use the installed or pinned CLI
  with `DISABLE_TELEMETRY=1` to `search` a short capability phrase, then `retrieve`
  its guide. Use official docs if the CLI would use an unpinned package. Follow
  repo constraints and decisions first, and record the guidance used in the PR.
