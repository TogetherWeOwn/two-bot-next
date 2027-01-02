#!/usr/bin/env bash
set -euo pipefail

# Retry apt-get update and install after clearing stale lists so a mid-sync
# Debian mirror does not fail a CI job before any test runs.
if [ "$#" -lt 1 ]; then
  echo "usage: apt_install.sh <package>..." >&2
  exit 2
fi

lists_dir="${APT_LISTS_DIR:-/var/lib/apt/lists}"
max_attempts="${APT_INSTALL_ATTEMPTS:-4}"
base_pause="${APT_INSTALL_PAUSE_SECONDS:-5}"

status=0
for attempt in $(seq 1 "$max_attempts"); do
  rm -rf "${lists_dir:?}"/*
  if apt-get update -qq && apt-get install -y -qq --no-install-recommends "$@" >/dev/null; then
    rm -rf "${lists_dir:?}"/*
    exit 0
  else
    status=$?
  fi
  if [ "$attempt" -ge "$max_attempts" ]; then
    exit "$status"
  fi
  sleep $((attempt * base_pause))
done
