# Development

## First checkout

Set up for focused development, push a PR branch for GitHub Actions verification, then
read the runbooks before touching staging.

Prerequisites:

- Rust from `rust-toolchain.toml` (1.100.0 with rustfmt and clippy). The Dockerfile's
  `rust:1.100-trixie` builder must match it; bump both together.
- `cmake` (the music audio crates build native code) and Python 3.11+ (repo scripts).
- Node 24 for the Worker in `wrangler/` (`npm ci --prefix wrangler`).
- No secrets are needed for any local test. Secret values live in GitHub Actions
  secrets and Worker secrets, never in this repository.

```sh
cargo fetch --locked
npm ci --prefix wrangler
```

## Verification: GitHub Actions first

[`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) runs lint, the build, the Rust
tests against a disposable Postgres service, the Worker and deploy-tooling checks
(`worker check`) and the container smoke (`container smoke`). Its aggregate gate is the
`Check` job.

Local hooks and CI share one Rust check definition in
[`.config/rust-checks.sh`](../../.config/rust-checks.sh). `make setup` and
`scripts/setup-worktree.sh` run `.githooks/install.sh` to wire `.githooks/pre-push` in every
worktree while keeping any pre-existing `core.hooksPath` hooks active. A failed check blocks the
push even when one of those hooks runs it and ignores the result. Before a push leaves the
machine, `.config/rust-checks.sh prepush` computes the trial merge with the target base branch,
applies `.github/actions/ci-inputs/inputs.sh keep-only rust` in `target/prepush/tree`, and runs
formatting, workspace clippy with all features, `two-bot-core` `db`-only clippy, standalone
`two-bot` test checks, and `rustdoc` with `-D warnings`. When local build capacity is reserved
(exit `75`), set `TWO_BOT_PREPUSH_BOAT_ID=<sandbox-id>` to run the same shared check on your
Boat sandbox before the push. To check a commit by hand, run `scripts/prepush --commit HEAD`.

Rust builds
on the shared development host go through the bounded Cargo pool:

```sh
python3 scripts/cargo_cache.py run -- test -p <package> <fully_qualified_test_name> -- --exact
```

Database tests run only against the disposable test database CI provides, never staging or
production. Record the reviewed head SHA and the exact-head Actions run and job links as CI
evidence, not local transcripts.

A pull request skips the Rust jobs when it only changes files in
[`.github/ci-inputs/not-rust.txt`](../../.github/ci-inputs/not-rust.txt), and the container smoke
when it only changes files in [`not-image.txt`](../../.github/ci-inputs/not-image.txt). Any other
file runs the job, including one that no list names. On a pull request, those jobs delete the listed
files before they start. When a Rust test or the image starts to read one, exclude it from the list
in the same change. Pushes to `main` run every job with the whole checkout.

## Staging and production

Every merge to `main` deploys production automatically through
[`deploy-production.yml`](../../.github/workflows/deploy-production.yml) —
no staging soak, no reviewer, no SHA input. Labeling a same-repository PR
`preview` deploys its head to the shared staging Worker through
[`deploy-preview.yml`](../../.github/workflows/deploy-preview.yml) instead;
removing the label or closing the PR hands staging back to `main` through
`deploy-preview-cleanup.yml`. The music worker deploys through
`deploy-music-staging.yml` and `deploy-music-production.yml`. The [production
deploy reference](../production-deploy.md) and the [runbook](../runbook.md)
give the order. Version tags are covered in [03_release.md](./03_release.md).
