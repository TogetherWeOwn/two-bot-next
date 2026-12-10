# two-bot-next

two-bot-next is the Together We Own Discord bot (Owen), written in Rust and run as one always-on Cloudflare Container (`lite`) behind a Worker and Durable Object in `wrangler/`. The Rust workspace is in `crates/` (Twilight gateway and REST in `crates/discord`, the executable service in `crates/bot`, framework-free domain logic in `crates/core`, stores in `crates/store`, the music worker in `crates/music-*`). It shares its PlanetScale Postgres schema contract with two-web-next. Deploy, admission and rollback tooling the workflows run lives in `scripts/` and `.github/scripts/`. Durable decisions are the ADRs in `docs/adr/`; on-call starts at `docs/runbook.md`.


## What makes two-bot-next special?

- **The live bot stays up.** Owen is always on in the TWO server; a change that risks the gateway connection, readiness or rollback waits until it is safe.
- **Members' data stays private.** Credentials stay in `Secret<T>`, logs never echo them, and the shared schema stays compatible with two-web-next.
- **One server.** Owen serves the Together We Own Discord server only; it is not a bot for other servers.
- **Cheap to run.** One `lite` Container; a cost improvement that is worth doing is done now, even when today's saving is small.
- **Measured.** Alerts, readiness and deploy-to-PR correlation tell us what changed and when.

## A note from Ricky

I like ambitious ideas, simple systems, and software that feels obvious. Do not preserve complexity just because it already exists. Do not introduce machinery because it looks architecturally impressive. Understand the real constraint, then fight for the smallest model that makes the correct behavior unsurprising.

Channel both "measure twice, cut once" and "yagni". Fight scope creep. Try to honor the dev's intent in both a minimal and realistic fashion.

The rest of this document is meant to help you navigate the codebase and make changes effectively. Think of these instructions less as "hard rules", more as "good defaults". The developer's preferences should be able to override anything here.

Of note: Most two-bot-next changes come from AI agents running in T3 Code on a shared machine that also runs other projects' dev servers and agents. Be careful with processes, ports and data that are not yours. When you find a problem, fix its cause instead of working around it, and write code the next agent can read and change safely.

## Terminology

Say member for anyone in the TWO Discord server, server staff for moderators and admins, operator for whoever runs deploys and on-call, and we, us or maintainers for Ricky and the agents building Owen.
- Domain terms (room, caretaker, cutover, staging soak, promotion): [00_glossary.md](docs/internals/00_glossary.md).

## The ways to hurt yourself

1. **Killing by pattern.** Never `pkill -f`, `pgrep | kill`, or `kill` a PID you found by matching a name, path, or worktree string. Your own agent process has this worktree's path in its argv, and this machine runs several other dev servers at once. Kill only a PID you captured at spawn, or the owner of your port from `ss -H -ltnp` after confirming `/proc/<pid>/cwd` is your worktree.
1. **Deploying from the wrong place.** Merging to `main` deploys production: `deploy-production.yml` runs on every push to `main` (and by `workflow_dispatch` on `main` to redeploy), with no staging soak, reviewer or SHA input, and finishes in about 15 minutes. Never deploy, migrate or change secrets from a laptop, and never merge a PR you would not want live in minutes. To undo a change, merge a revert; follow the [production deploy reference](docs/production-deploy.md).
1. **Leaking a credential.** Credentials live in `two_bot_core::Secret<T>`; printing a raw sqlx error, panic or remote HTTP body can echo one ([SECURITY.md](SECURITY.md)).
1. **Breaking the shared database.** two-web-next reads the same PlanetScale schema, and a merged migration applies to production automatically before the new code serves. Ship migrations as expand/contract: the release that is live must keep working on the new schema, so a column or table is dropped or renamed only in a later release, after the code stopped using it, and a new column is nullable or has a default. The `migration safety` job in `Check` fails a PR that breaks this.
1. **Losing Durable Object state.** Readiness, alerts, the ownership fence and staging lifecycle live in Durable Object SQLite; never drop or rename that storage.

## Hit every surface

The most common defect in this repo is a change that works on the path you tested and is missing everywhere else. Before calling member-facing work done, walk this list and say which entries applied:

- **Commands.** A command change updates the compiled registry in `crates/core`, the generated reference (`python3 scripts/generate_command_reference.py`) and [docs/commands.md](docs/commands.md).
- **Settings.** A new setting key lands in the catalog and [docs/configuration.md](docs/configuration.md).
- **Schema.** A schema change lands in `sql/` and `migrations.lock`, stays compatible with two-web-next's shared contract and with the release that is live (expand/contract), and applies to production from `deploy-production.yml` when it merges. A preview that needs it on the staging database uses `staging-migrate.yml`.
- **Deploy lanes.** A new binding, secret or variable lands in `wrangler/wrangler.toml`, `deploy-production.yml`, `deploy-preview.yml` and the [runbook](docs/runbook.md).

- **Docs.** Check whether the change makes existing guidance inaccurate. Follow [Documentation](#documentation).

## Dev servers and test data

See [00_development.md](docs/operations/00_development.md) for setup, the Cargo pool, and database tests. Agent-specific rules:

- **Rust builds** on the shared development host go through the bounded Cargo pool: `python3 scripts/cargo_cache.py run -- <cargo args>`. Never run a bare compiling Cargo command or a full workspace suite there; reproduce one failing test or crate.
- **Database tests** run only against the disposable test database CI provides, never staging or production credentials.
- **Process lifecycle:** Start dev servers, and builds from your own shell so they exit with your session—never detach with `systemd-run`, `nohup`, `setsid`, or `tmux` unless asked. Stop background tasks with your harness's own stop.
- **Staging** is the PR preview: label a same-repository PR `preview` and `deploy-preview.yml` deploys its head to the shared staging Worker (one preview at a time; removing the label or closing the PR returns staging to `main`). There is no local staging deploy.
- **Extra checkouts:** Put `git worktree add` next to this worktree, not in `/tmp`, and remove it when done.

## Verifying

- Before you push, run `cargo fmt --check`, `cargo clippy -p <crate> --all-targets -- -D warnings`, and `cargo test -p <crate>` for each crate you touched. **Do not run workspace-wide checks** (`cargo clippy --workspace`, `cargo test --workspace`) unless asked—CI owns the full suite.
- Iterate with `cargo test -p <crate> <name>` for one test and `cargo check -p <crate>` for the type check.
- Proof of a fix is not automatically a permanent test: commit a new test only when it clears the keep bar in [15_testing.md](docs/internals/15_testing.md) (zero new tests is valid, and almost never add a new standalone test file for a single bug fix). Follow [15_testing.md](docs/internals/15_testing.md).
- Give user-visible member-facing changes one integrated pass in a real client: `test-app` (primary agent only; subagents do not launch dev servers). Inspect the rendered result and walk the flow as a user using the feature—checking layout, visual hierarchy, and ergonomics—and fix anything rough until you are satisfied before handing back. Report the build revision you checked and what you saw; member-facing flows are verified on the TWO Staging guild through a `preview` label before merge, because merging deploys production.

## Pull requests

- Never make a PR unless the developer explicitly asks you to do so.
- Conventional commit titles, plain language: `fix(core): short plain description`.
- Body: the problem in a sentence or two, then how you fixed it. In Verification, list your proof (including ephemeral repro output or captures); `Tests kept: none` is normal when a fix does not clear the keep bar. End with the model and harness that did the work.
- UI changes need before/after images; motion or timing needs a short video. Upload PR evidence to GitHub—never commit PR-only screenshots or assets.
- One request is one PR. Split only when asked. Outside contributions follow [CONTRIBUTING.md](CONTRIBUTING.md#one-problem).
- When babysitting: watch the PR with your forge tooling and end your turn. Do not poll or sleep. Verify each bot finding against the source, fix real ones, dismiss false positives with a written reason. Stay quiet when nothing is new; stop when bots are green on the latest commit.

## Documentation

Most code changes do not need an internal documentation change. Agents can read the code.

- `docs/internals/` is for architectural decisions and their reasons, constraints that span components, and implementation traps that are hard to discover from the source. Before adding a paragraph, ask what a maintainer would get wrong without it. If reading the relevant code answers the question, leave it out.
- Do not document every feature, enumerate fields, methods, constants, timeouts, or migration numbers, narrate control flow, maintain file catalogs, or append PR summaries. Anything that can drift will drift; types, tests, and code already record the implementation. The glossary defines shared vocabulary; it is not a feature index.
- A local reason the code can't show goes in a short nearby code comment. Use an internal doc when the reasoning crosses boundaries or needs context the code cannot carry well. Link to the relevant source instead of copying it.
- When a documented decision or constraint changes, rewrite or remove the affected text. Do not append another account of the new behavior. A new internal page needs a distinct, durable reason to exist.
- `docs/user/` helps users accomplish tasks in the shipped product's voice, without implementation details or contributor tooling. Focus on what a feature does, how to start, and anything unintuitive—not descriptions of buttons, layouts, or UI tweaks.
- `docs/operations/` holds maintainer setup, release, and debugging runbooks. Keep end-user server instructions in `docs/user/`.

## Plans and work artifacts

- Do not commit implementation plans, research notes, or agent scratch files (keep temporary material outside the worktree).
- Track active maintainer work in its GitHub issue or project item; external proposals belong in Ideas discussions. A merged PR is the implementation record.

## Production facts

Read before cost, performance or deploy work. `t3-prodfacts` checks these citations against `main`; update a fact in the same PR as the config it cites.

- One always-on Cloudflare Container (`lite`, ENAM/US) behind a Worker and Durable Object. [`wrangler/wrangler.toml:1`] `one always-on Container behind a` [`wrangler/wrangler.toml:218`] `instance_type = "lite"` [`wrangler/wrangler.toml:219`] `max_instances = 1` [`wrangler/wrangler.toml:222`] `regions = ["ENAM"]`
- The root Dockerfile builds the release bot for a distroless runtime. [`wrangler/wrangler.toml:216`] `image = "../Dockerfile"` [`Dockerfile:57`] `RUN cargo rustc --release --locked --package two-bot --bin two-bot` [`Dockerfile:87`] `FROM gcr.io/distroless/base-nossl-debian13:nonroot`
- The container reaches PlanetScale Postgres (AWS us-east-1) directly through sqlx and the `DATABASE_URL` Worker secret. [`wrangler/wrangler.toml:4`] `Secrets (DISCORD_TOKEN, DATABASE_URL) are set as Worker secrets` [`wrangler/wrangler.toml:51`] `AWS us-east-1` [`crates/sqlx/Cargo.toml:19`] `"postgres",`
- Staging and production both use PlanetScale Postgres; the bot shares its schema contract with two-web-next. [`README.md:41`] `PlanetScale in production and staging` [`README.md:41`] `the bot and two-web-next`
- The Worker declares no D1, KV, R2 or Hyperdrive. Durable Object SQLite holds operational state, including readiness, alerts, the ownership fence and staging lifecycle. Preserve it. [`wrangler/src/index.ts:476`] `const READINESS_KEY = "two-bot:readiness";` [`wrangler/src/index.ts:959`] `new OwnershipFence(this.ctx.storage)` [`wrangler/src/index.ts:960`] `new StagingLifecycle(this.ctx.storage)` [`wrangler/wrangler.toml`] !`d1_databases` [`wrangler/wrangler.toml`] !`kv_namespaces` [`wrangler/wrangler.toml`] !`r2_buckets` [`wrangler/wrangler.toml`] !`[[hyperdrive]]` [`wrangler/wrangler.toml:231`] `storage = "sqlite"`
- `go.two.gg` serves from the `REDIRECT_MAPPINGS_JSON` snapshot while the optional `REDIRECT_DB` Hyperdrive binding is absent. [`wrangler/wrangler.toml:66`] `created by the Operator, not declared here yet` [`wrangler/src/redirect-store.ts:13`] `Unbound, the Worker serves from`
- Keepalive keeps the container running, and billed, around the clock. [`wrangler/wrangler.toml:79`] `never lets the instance sleep` [`wrangler/wrangler.toml:246`] `KEEPALIVE_SECONDS = "60"`
- Every merge to `main` deploys production, with no staging soak, reviewer or SHA input; a dispatch from `main` redeploys it, and undoing a change means merging a revert. [`.github/workflows/deploy-production.yml:3`] `Every merge to main deploys production.` [`.github/workflows/deploy-production.yml:5`] `to undo a change, merge a revert` [`.github/workflows/deploy-production.yml:10`] `- main` [`.github/workflows/deploy-production.yml:11`] `workflow_dispatch:`
- The production workflow plans and applies pending schema migrations before it deploys when the migration paths changed since the live revision (or the live revision cannot be resolved); otherwise it skips both migration jobs and deploys. It then renders the Worker config. [`.github/workflows/deploy-production.yml:63`] `migrate_plan:` [`.github/workflows/deploy-production.yml:115`] `migrate_apply:` [`.github/workflows/deploy-production.yml:273`] `--config wrangler.toml --out "$config"`
- Staging (TWO Staging) and production (TogetherWeOwn) each define the Container and Durable Object. Staging is the labeled-PR preview: one same-repository PR at a time. [`wrangler/wrangler.toml:148`] `TWO_GUILD_NAME = "TWO Staging"` [`wrangler/wrangler.toml:247`] `TWO_GUILD_NAME = "TogetherWeOwn"` [`wrangler/wrangler.toml:85`] `Staging is the labeled-PR preview (deploy-preview.yml).` [`.github/workflows/deploy-preview.yml:5`] `One preview serves at a time`

## Where code lives

- `crates/core/`: framework-free domain logic, the compiled command registry and router, settings and feature stores (`db` feature).
- `crates/discord/`: Twilight gateway and REST adapters, event normalization, gateway recovery and action execution.
- `crates/bot/`: the `two-bot` executable: gateway supervision, readiness endpoints, runtime wiring and website jobs.
- `crates/store/`, `crates/sqlx/`, `crates/cutover/`: Postgres stores, the pinned SQLx wrapper, and cutover and backup helpers.
- `crates/music-*`: the music worker (`music-worker`, `music-worker-dave`), audio pipeline and music service client.
- `crates/testsupport/`, `crates/voice-probe/`, `tests/`, `fuzz/`: test support, the voice probe, cross-crate tests and fuzz targets.
- `wrangler/`: the Cloudflare Worker and Durable Object in front of the Container, with its own npm tests.
- `sql/`, `migrations.lock`: schema and migrations shared with two-web-next.
- `scripts/`, `.github/scripts/`, `bin/`, `deploy/`: deploy, admission, smoke, rollback and release tooling the workflows run, with their tests.
- `docs/`: ADRs (`docs/adr/`), runbooks, feature contracts and the docs map (`docs/README.md`).


### Internal docs by area

Read the matching doc before changing code in that area; code review enforces them.

| Area | Read first |
| ---- | ---------- |
| Architecture | [00_glossary.md](docs/internals/00_glossary.md), [01_architecture.md](docs/internals/01_architecture.md), [ADRs](docs/adr/0001-discord-framework.md) |
| Security | [SECURITY.md](SECURITY.md), [threat-model.md](docs/threat-model.md) |
| Operations and deploys | [runbook.md](docs/runbook.md), [production-deploy.md](docs/production-deploy.md) |
| Commands | [commands.md](docs/commands.md), [command-publish.md](docs/command-publish.md) |
| Testing | [15_testing.md](docs/internals/15_testing.md) |

## Taste

- One gateway session in one always-on Container; the Worker routes and keeps it alive, it never owns the gateway.
- Inferred types over annotations. `unwrap()` and `unsafe` are the enemy.
- Default to no comment. Write one only for a constraint, external quirk, or invariant the code can't show (1–4 lines max; reviewers enforce this).
- Security matters, but do not over-index on dev-mode or maintainer-only features. Read [SECURITY.md](SECURITY.md) before auditing or triaging reports.
- If a rule here fights the task in front of you, say so loudly and get a human sign-off before breaking it.
