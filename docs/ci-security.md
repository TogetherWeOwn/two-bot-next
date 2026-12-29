# CI security gates

`ci.yml` has one required check, `Check`, an aggregate over every other job.
`Lint` runs rustfmt, clippy, rustdoc, cargo-deny and the `Secret<T>` Debug guard
(`scripts/check-secret-debug.py`). `ci.yml` grants `contents: read` at workflow
scope and every checkout in it sets `persist-credentials: false`; the deploy
workflows default to `permissions: {}` and declare job-specific grants. Other
workflows (for example `pr-limits.yml`) carry their own permissions and checkout
settings. Untrusted PR metadata travels through environment variables, never interpolated
into shell source. The [public-hosted runner contract](#public-hosted-runner-contract)
covers runner selection.

## Audio-receive policy

Only `crates/music-audio` and `music-worker` may use crates.io `opusic-sys = "=0.7.9"`,
`opusic-c = "=1.6.1"`. The music worker alone links the send-only libdave bindings. Songbird and davey stay banned workspace-wide.
Link bundled Opus statically. The image ships a stripped `/music-worker`, and no CI job inspects its symbols.
To inspect them, build with `CARGO_PROFILE_RELEASE_STRIP=none cargo build --release --locked -p music-worker`.

The worker's `#![cfg(test)]` module in `src/tests.rs` decrypts only synthetic RTP packets.
The worker sets `self_deaf=true` on every Discord voice-state update.
Launch requires a staging test with two people speaking and zero incoming frames received or decoded.
The worker's ELF may use the runtime loader only through `music-worker-dave`, from one call site, and it may name no shared object besides
the pinned `/opt/dave/lib/libdave.so` and its own `NEEDED` libraries, which must be bare names (the raw-byte name scan is a heuristic,
since Rust literals run together). It may carry no `AUDIT`, `DEPAUDIT`, `FILTER`, `AUXILIARY`, `RPATH` or `RUNPATH` tag, and its one
`PT_INTERP` must be exactly `/lib64/ld-linux-x86-64.so.2`. In source, only `music-worker-dave` may use the loader. Its release sources
have one unaliased `libloading` import and one path-free constructor, `Library::new(LIBDAVE)`, with `LIBDAVE` the pinned path and named
nowhere else. They have one symbol lookup, which takes only literal names from the audited export list. Other loads live only in files
that open with `#![cfg(test)]` or `#![cfg(debug_assertions)]`, and no release profile may enable debug assertions. Only that crate may depend on `libloading`.
No workspace source and no worker ELF may name the libdave decryptor (`daveDecryptor*`), so no symbol lookup can reach it.
Inbound datagrams are read into a 75-byte buffer: enough to recognize control traffic, so at most 75 bytes of any media are copied.
The product promise remains "never listens to, receives, records or transcribes anyone's voice".

## CodeQL

CodeQL runs through GitHub's default setup, not a repository workflow, and both
the org and repository rulesets require its code-scanning results at
`high_or_higher`. The former advanced-setup `CodeQL` workflow and its
`Trusted CodeQL` check no longer exist.

## Staging deployment

There is no standing "deploy every merge to staging" workflow. Staging is the
shared Worker that preview deploys use: `deploy-preview.yml` deploys a
same-repository PR's head to it when the PR carries the `preview` label (every
push to the PR while labeled redeploys it), and `deploy-preview-cleanup.yml`
redeploys `main` to it when the label is removed or the PR closes (skipped
while another open PR still holds the label). One preview serves at a time
(concurrency group `two-bot-preview`). See [production-deploy.md](production-deploy.md#previews-replace-staging).

`CLOUDFLARE_ACCOUNT_ID` is a shared secret across the `staging` and
`production` Environments with no repository-scope copy. Staging jobs read
`STAGING_CLOUDFLARE_API_TOKEN` and `STAGING_OWNERSHIP_CONTROL_TOKEN`, scoped
to Worker scripts `two-bot-next-staging`, `two-music-staging` and
`two-music-followups-staging` (Individual Workers Editor) plus account-level
Containers/Cloudchamber access for the rollout; Cloudflare answers 403 for any
production Worker script read or write. `scripts/staging_token_boundary.py`
is the live negative test (production Workers must answer 403, staging 200);
run it after any re-scope.

Previews run the PR's own code with the `staging` Environment's secrets, so
that Environment allows `main`, `refs/pull/*/merge` and, for a Music release, `production-*` tags. Anyone who can push a
branch can therefore use `STAGING_CLOUDFLARE_API_TOKEN` and the other staging
secrets, and the Containers/Cloudchamber grant is account-wide: this token can
still list (and, by the same grant, change) the production container
application, which receives `DATABASE_URL` and `DISCORD_TOKEN`. Keep push
access to trusted people and agents only; the label gates the deploy, not the
code.

There is no staging schema-drift gate or staging rollback drill workflow
anymore. `staging-migrate.yml` still plans/applies staging migrations
on its own dispatch (unchanged); nothing gates a Worker deploy to staging on
that plan, since staging deploys now come from `deploy-preview.yml` and
`deploy-preview-cleanup.yml`, not a dedicated staging CI pipeline.

## Production route

`deploy-production.yml` is the one live deployment workflow. It starts only by
`workflow_dispatch`, and `.github/scripts/release-gate.sh` stops it unless its
commit is the head of `main` with a green `Check`. There is no staging-run gate
and no SHA input. Its
`deploy` job runs in GitHub environment `production`, needs `changes`,
`live_check` and `migrate_apply` (or its skip), and is scoped to this repository on
a `production-*` tag, the only ref that its environment admits. `migrate_plan`/`migrate_apply` run in the
`production-migrate-plan`/`production-migrate-apply` environments with no
approval step. See [production-deploy.md](production-deploy.md) for the full
job breakdown and the automatic rollback on a failed readiness check.

Same-repo reusable calls (`staging-soak.yml`, `voice-synthetic.yml`) use a
`./.github/workflows/` path at the caller's commit, and each caller grants only
what the called workflow needs. Under a default-deny top level, a called
workflow can only narrow the caller's grant.

Environment settings, secrets, branch protection, and deployments are not
modified by this code change. An inaccessible environment API response is not
proof of protection or proof of absence. Never create/substitute credentials to
resolve such a response.

## Console macros

All six Cargo packages inherit workspace Clippy `print_stdout = "deny"` and
`dbg_macro = "deny"`. Only the nine cutover operator binary modules and the bot
backup/database-role CLI modules, the preflight report/help functions, and the
local metrics measurement example allow stdout for intentional human/JSON/SQL output. Debug
macros remain denied even in CLI code. Runtime/library code uses tracing.
Regression fixtures verify every package inherits the lint policy and the
stdout exception paths remain CLI-only. CI Clippy provides compilation-based
enforcement; those offline configuration fixtures are not a replacement for it.

## Static audit exceptions

`deploy-production.yml` triggers only on `workflow_dispatch` — no
`workflow_run` trigger, so there is no
`dangerous-triggers` suppression to carry. It has two `github-env`
suppressions in the `deploy` job: the deploy-ID computation step (the script
prints only a shape-enforced `DEPLOY_ID=<id>` line) and the config-render
step (writes only a fixed `$RUNNER_TEMP` path), neither fed by trigger,
input or API data.

Pedantic zizmor may report informational `superfluous-actions` advisories for
remaining pinned Rust toolchain Actions. Their Action SHAs and pin comments
are preserved until those callers migrate.

## Public-hosted runner contract

Every `ci.yml` job runs on `ubuntu-latest` unless the repository variable
`CI_HEAVY_RUNNER` is `boat` and the run is a first attempt on protected `main`
or a same-repository PR into `main`, started by `Rick7C2`,
`togetherweown[bot]` or `two-ops-agent-2[bot]` (both the original and the
triggering actor). Reruns, forks, other refs and other actors fall back to
`ubuntu-latest`. The `worker` job also has a fallback: a same-repository PR
(including reruns and any actor) uses `blacksmith-2vcpu-ubuntu-2404` when
`CI_BLACKSMITH_2VCPU` has that value. The `lint` and `worker` runner
expressions in [`ci.yml`](../.github/workflows/ci.yml) are the source of truth.
A runner limit can delay or refuse a job even when the route is allowed.

## Native Rust setup

Rust setup in `ci.yml` executes `.github/scripts/install-rust-toolchain.sh` with an exact
`RUST_TOOLCHAIN` and explicit `RUST_COMPONENTS`, matching `rust-toolchain.toml`. Native setup
installs the minimal profile without self-update, selects the same default, and
verifies the explicit toolchain. Existing fail-closed retry steps and their
conditions remain. No migrated lane requested extra targets or a directory
override, or consumed the former action's outputs. The Cargo incremental/color
defaults are preserved.

Hosted Ubuntu and the pinned Rust job containers must supply `rustup`, `cargo`
and `rustc` on PATH. Missing tools fail explicitly; setup never runs a downloaded
bootstrap or silently uses the image's moving default. Offline shim tests prove
argument boundaries and failures, not hosted tool availability or compilation.
