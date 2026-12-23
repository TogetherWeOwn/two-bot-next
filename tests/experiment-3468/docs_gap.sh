#!/usr/bin/env bash
# Shows the bug the old routing had: a pull request that only changes a page the Rust tests
# read skipped those tests. Run from the repository root; needs history back to $before.
set -euo pipefail
before=${1:-8110ad0bb}
folder=$(mktemp -d)
trap 'rm -rf "$folder"' EXIT
git clone -q --shared . "$folder/checkout"
git show "$before:.github/scripts/ci-changes.cjs" > "$folder/old.cjs"
cd "$folder/checkout"
echo "A made-up line." >> docs/metrics.md
git -c user.name=test -c user.email=test@example.invalid commit -qam "change one page"
git diff --name-only HEAD^1 HEAD > "$folder/pages"
echo "changed: $(cat "$folder/pages")"
echo "before: $(node "$folder/old.cjs" --paths "$folder/pages" 2> /dev/null | grep '^test=')"
echo "after: test=$(bash .github/actions/ci-inputs/inputs.sh changed rust HEAD^1)"
