#!/bin/sh
# Semgrep Rust rules (HARD), run inside the digest-pinned official
# semgrep/semgrep image (see .github/workflows/check.yml and
# docs/quality-gates.md "Scanner dependency triage"). The image supplies
# semgrep, git, python3 and certifi, so the repo tracks no scanner manifest.
# Expects QUALITY_BASE and QUALITY_HEAD; fails closed if either is unset.
set -eu
: "${QUALITY_BASE:?QUALITY_BASE is required}"
: "${QUALITY_HEAD:?QUALITY_HEAD is required}"
cd "$(dirname "$0")/../.."
# The image's Docker mode otherwise expects the code under /src.
SEMGREP_SRC_DIRECTORY="$(pwd)"
export SEMGREP_SRC_DIRECTORY
semgrep --version
python3 scripts/ci/check-semgrep-trust-store.py
python3 scripts/ci/check-semgrep-warn.py \
  --base-ref "$QUALITY_BASE" --head-ref "$QUALITY_HEAD" --semgrep semgrep
