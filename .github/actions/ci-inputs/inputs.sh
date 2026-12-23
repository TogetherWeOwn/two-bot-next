#!/usr/bin/env bash
# inputs.sh changed <list> <base commit>: print true when a path on the list changed.
# inputs.sh keep-only <list>: delete every tracked file that is not on the list.
set -euo pipefail

mapfile -t paths < <(grep -v '^#' ".github/ci-inputs/$2.txt")
[ "${#paths[@]}" -gt 0 ]

case "$1" in
  changed)
    if git diff --quiet --no-renames "$3" HEAD -- "${paths[@]}"; then
      echo false
    elif [ $? -eq 1 ]; then
      echo true
    else
      exit 1
    fi
    ;;
  keep-only)
    kept=$(mktemp)
    trap 'rm -f "$kept"' EXIT
    git ls-files -- "${paths[@]}" | sort > "$kept"
    git ls-files | sort | comm -23 - "$kept" | tr '\n' '\0' | xargs -0 --no-run-if-empty rm -f --
    ;;
  *) exit 2 ;;
esac
