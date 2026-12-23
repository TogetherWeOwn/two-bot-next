# Development

## First checkout

Set up for focused development, push a PR branch for GitHub Actions verification, then
read the runbooks before touching staging. Full suites and CI gates do not run locally.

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

Push commits to the PR branch and open a draft PR while the work is incomplete.
[`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) runs lint, the build, the Rust
tests against a disposable Postgres service, the Worker and deploy-tooling checks
(`worker check`) and the container smoke (`container smoke`). Its aggregate gate is the
`Check` job. Do not reproduce this workflow as a local full suite.

A pull request skips the Rust jobs when it only changes files in
[`.github/ci-inputs/not-rust.txt`](../../.github/ci-inputs/not-rust.txt), and the container smoke
when it only changes files in [`not-image.txt`](../../.github/ci-inputs/not-image.txt). Any other
file runs the job, including one that no list names. On a pull request, those jobs delete the listed
files before they start. When a Rust test or the image starts to read one, exclude it from the list
in the same change. Pushes to `main` run every job with the whole checkout.

Locally, reproduce a single failing test or crate from the failing Actions job. Rust builds
on the shared development host go through the bounded Cargo pool:

```sh
python3 scripts/cargo_cache.py run -- test -p <package> <fully_qualified_test_name> -- --exact
```

Database tests run only against the disposable test database CI provides, never staging or
production. Record the reviewed head SHA and the exact-head Actions run and job links as CI
evidence, not local transcripts.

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
