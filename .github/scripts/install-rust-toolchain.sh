#!/usr/bin/env bash
set -euo pipefail
command -v rustup
command -v cargo
command -v rustc

[[ ${RUST_TOOLCHAIN:-} =~ ^([0-9]+\.[0-9]+\.[0-9]+|nightly-[0-9]{4}-[0-9]{2}-[0-9]{2})$ ]] || {
  printf '%s\n' 'An exact Rust toolchain is required' >&2
  exit 1
}
export CARGO_HOME=${CARGO_HOME:-"$HOME/.cargo"}
[[ $CARGO_HOME != *$'\n'* && $CARGO_HOME != *$'\r'* ]] || {
  printf '%s\n' 'Invalid Cargo home' >&2
  exit 1
}
flags=()
components_input=${RUST_COMPONENTS:-}
read -r -a components <<< "${components_input//,/ }"
for component in "${components[@]}"; do
  flags+=(--component "$component")
done
if [[ ${TWO_RUSTUP_NO_UPDATE:-} == 1 && ${#components[@]} -eq 0 ]]; then
  flags+=(--no-update)
fi
export RUSTUP_PERMIT_COPY_RENAME=1
log=$(mktemp)
trap 'rm -f "$log"' EXIT
for attempt in 1 2 3 4 5; do
  if rustup toolchain install "$RUST_TOOLCHAIN" "${flags[@]}" --profile minimal --no-self-update --force-non-host 2>&1 | tee "$log"; then
    break
  else
    status=$?
  fi
  if [[ $attempt == 5 ]] || ! grep -Fq 'checksum failed for ' "$log" \
      || ! grep -Fq 'this is likely due to an ongoing update of the official release server' "$log"; then
    exit "$status"
  fi
  printf 'Retrying rustup toolchain install in 30 seconds (retry %s of 4)\n' "$attempt" >&2
  sleep 30
done
rustup default "$RUST_TOOLCHAIN" --force-non-host
rustc +"$RUST_TOOLCHAIN" --version --verbose

printf 'CARGO_HOME=%s\n' "$CARGO_HOME" >> "$GITHUB_ENV"
if [[ ! -v CARGO_INCREMENTAL ]]; then
  printf '%s\n' 'CARGO_INCREMENTAL=0' >> "$GITHUB_ENV"
fi
if [[ ! -v CARGO_TERM_COLOR ]]; then
  printf '%s\n' 'CARGO_TERM_COLOR=always' >> "$GITHUB_ENV"
fi
