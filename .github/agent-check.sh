#!/usr/bin/env bash
# One command per named check, the same locally and in .github/workflows/agent-check.yml.
# The names must match that workflow's options. `worker` is not CI's `worker check`:
# it leaves out the npm audit and the env bindings check.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
case "$*" in
  fmt) cargo fmt --all -- --check ;;
  clippy)
    cargo clippy --workspace --lib --bins --all-features --locked -- -D warnings
    cargo clippy --workspace --tests --examples --benches --all-features --locked -- \
      -D warnings \
      -A clippy::unwrap_used \
      -A clippy::expect_used \
      -A unfulfilled_lint_expectations
    ;;
  worker)
    cd wrangler
    npm ci
    npm run typecheck
    npm test
    ;;
  *)
    echo "usage: agent-check.sh fmt|clippy|worker" >&2
    exit 64
    ;;
esac
