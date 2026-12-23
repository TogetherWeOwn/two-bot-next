#!/usr/bin/env bash
# Build the bot the harness measures: build.sh OUT [CHECKOUT]
# Release code without the final link-time optimisation. That step changes speed and size, not queries.
set -euo pipefail
ROOT=$(realpath "${2:-$(dirname "$0")/../..}")
export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_PROFILE_RELEASE_STRIP=true
(cd "$ROOT" && cargo build --release --locked -p two-bot --bin two-bot)
mkdir -p "$(dirname "$1")" && cp "$ROOT/target/release/two-bot" "$1"
