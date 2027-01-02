#!/usr/bin/env bash
# inputs.sh changed <job> <base commit>: print false when only files the job does not read changed.
# inputs.sh keep-only <job>: delete every tracked file the job does not read.
set -euo pipefail

mapfile -t unread < <(grep -v '^#' ".github/ci-inputs/not-$2.txt")
[ "${#unread[@]}" -gt 0 ]

case "$1" in
  changed)
    all=$(git diff --name-only --no-renames "$3" HEAD)
    unread_changes=$(git diff --name-only --no-renames "$3" HEAD -- "${unread[@]}")
    if [ "$all" = "$unread_changes" ]; then echo false; else echo true; fi
    ;;
  keep-only) git ls-files -z -- "${unread[@]}" | xargs -0 --no-run-if-empty rm -f -- ;;
  *) exit 2 ;;
esac
