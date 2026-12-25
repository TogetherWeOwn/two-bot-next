#!/usr/bin/env bash
# Shared helpers for two-bot-next PR #3649 Boat verification scripts.
# Enforces Node 22 (matching .github/workflows/ci.yml) and scrubbed environments.
set -euo pipefail

REVIEW_TMP_ROOT="${REVIEW_TMP_ROOT:-/tmp/review-3649}"
REVIEW_HOME="${REVIEW_TMP_ROOT}/home"
REVIEW_TMP="${REVIEW_TMP_ROOT}/tmp"
REVIEW_NPM_CACHE="${REVIEW_TMP_ROOT}/npm-cache"
NODE22_DIR="${REVIEW_TMP_ROOT}/node22"

mkdir -p "$REVIEW_HOME" "$REVIEW_TMP" "$REVIEW_NPM_CACHE"

find_existing_node22() {
  local cand
  if command -v node >/dev/null 2>&1; then
    if node -v 2>/dev/null | grep -q '^v22\.'; then
      dirname "$(command -v node)"
      return 0
    fi
  fi
  for cand in \
    "${NODE22_DIR}/bin" \
    /opt/hostedtoolcache/node/22.*/x64/bin \
    /opt/hostedtoolcache/node/22.*/arm64/bin \
    "${HOME:-/root}/.nvm/versions/node"/v22.*/bin \
    /root/.nvm/versions/node/v22.*/bin \
    /usr/local/share/nvm/versions/node/v22.*/bin \
    "${HOME:-/root}/.local/share/fnm/node-versions"/v22.*/installation/bin; do
    if [ -x "$cand/node" ] && "$cand/node" -v 2>/dev/null | grep -q '^v22\.'; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

ensure_node22() {
  local existing arch dist_arch sums_url tar_name version expected_sha tar_path
  if existing="$(find_existing_node22)"; then
    NODE22_BIN="$existing"
    export NODE22_BIN
    export SCRUB_PATH="${NODE22_BIN}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    return 0
  fi

  arch="$(uname -m)"
  case "$arch" in
    x86_64|amd64) dist_arch="x64" ;;
    aarch64|arm64) dist_arch="arm64" ;;
    *)
      echo "Unsupported architecture for Node 22 download: $arch" >&2
      return 1
      ;;
  esac

  mkdir -p "$NODE22_DIR"
  sums_url="https://nodejs.org/dist/v22.24.0/SHASUMS256.txt"
  if ! curl -fsSL "$sums_url" -o "${REVIEW_TMP}/node22-SHASUMS256.txt" 2>/dev/null; then
    sums_url="https://nodejs.org/dist/latest-v22.x/SHASUMS256.txt"
    curl -fsSL "$sums_url" -o "${REVIEW_TMP}/node22-SHASUMS256.txt"
  fi

  tar_name="$(awk -v a="$dist_arch" '$2 ~ ("^node-v22\\.[0-9]+\\.[0-9]+-linux-" a "\\.tar\\.xz$") { print $2; exit }' "${REVIEW_TMP}/node22-SHASUMS256.txt")"
  expected_sha="$(awk -v f="$tar_name" '$2 == f { print $1; exit }' "${REVIEW_TMP}/node22-SHASUMS256.txt")"
  if [ -z "$tar_name" ] || [ -z "$expected_sha" ]; then
    echo "Could not resolve Node 22 tarball from $sums_url" >&2
    return 1
  fi

  version="$(printf '%s' "$tar_name" | sed -E 's/^node-(v22\.[0-9]+\.[0-9]+)-.*/\1/')"
  tar_path="${REVIEW_TMP}/${tar_name}"
  curl -fsSL "https://nodejs.org/dist/${version}/${tar_name}" -o "$tar_path"
  printf '%s  %s\n' "$expected_sha" "$tar_path" | sha256sum -c - >/dev/null
  rm -rf "$NODE22_DIR"
  mkdir -p "$NODE22_DIR"
  tar -xJf "$tar_path" --strip-components=1 -C "$NODE22_DIR"
  rm -f "$tar_path"

  NODE22_BIN="${NODE22_DIR}/bin"
  export NODE22_BIN
  export SCRUB_PATH="${NODE22_BIN}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
  if ! "${NODE22_BIN}/node" -v | grep -q '^v22\.'; then
    echo "Installed Node binary is not v22: $("${NODE22_BIN}/node" -v)" >&2
    return 1
  fi
}

# Run a single command in a scrubbed environment, recording exact exit code and monotonic wall time.
# Usage: run_scrubbed <cwd> <logfile> <cmd...>
# Sets globals LAST_RC and LAST_WALL_S.
run_scrubbed() {
  local cwd="$1"
  local logfile="$2"
  shift 2
  local t0 t1
  t0="$(python3 -c 'import time; print(f"{time.monotonic():.6f}")')"
  set +e
  (
    cd "$cwd"
    env -i \
      PATH="$SCRUB_PATH" \
      HOME="$REVIEW_HOME" \
      TMPDIR="$REVIEW_TMP" \
      npm_config_cache="$REVIEW_NPM_CACHE" \
      CI=true \
      LANG=C.UTF-8 \
      LC_ALL=C.UTF-8 \
      "$@"
  ) >"$logfile" 2>&1
  LAST_RC=$?
  set -e
  t1="$(python3 -c 'import time; print(f"{time.monotonic():.6f}")')"
  LAST_WALL_S="$(python3 -c "print(f'{float(${t1}) - float(${t0}):.3f}')")"
}
