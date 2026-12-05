#!/bin/sh
# Semgrep Rust rules (HARD). CI puts the hash-pinned scanner environment
# first on PATH so the trust-store check and scan use the same installation.
# Expects QUALITY_BASE and QUALITY_HEAD; fails closed if either is unset.
set -eu
: "${QUALITY_BASE:?QUALITY_BASE is required}"
: "${QUALITY_HEAD:?QUALITY_HEAD is required}"
cd "$(dirname "$0")/../.."
semgrep --version
python3 scripts/ci/check-semgrep-trust-store.py
python3 scripts/ci/check-semgrep-warn.py \
  --base-ref "$QUALITY_BASE" --head-ref "$QUALITY_HEAD" --semgrep semgrep
