#!/bin/bash
# Prepare both snapshots before project setup. Keep the Git object store outside the checkout.
set -euo pipefail
remote=$1
spec=$2
work=$3
snapshots=$4
objects=$5
base=$(jq -er .revision "$spec")
head=$(jq -er .head "$spec")
pr=$(jq -er .pr "$spec")
[[ $base =~ ^[0-9a-f]{40}$ && $head =~ ^[0-9a-f]{40}$ && $pr =~ ^[1-9][0-9]*$ ]]
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0
git init -q --bare --template= "$objects"
source_ref="refs/pull/$pr/head"
if jq -e 'has("fetch_sha")' "$spec" >/dev/null; then
    test "$(jq -er .fetch_sha "$spec")" = "$head"
    source_ref=$head
fi
git --git-dir="$objects" fetch -q --no-tags "$remote" "$base" "$source_ref"
export GIT_DIR="$objects"
test "$(git rev-parse --verify "FETCH_HEAD^{commit}")" = "$base"
test "$(git rev-parse --verify "$base^{commit}")" = "$base"
test "$(cut -f1 "$objects/FETCH_HEAD" | sed -n 2p)" = "$head"
if ! tree=$(git merge-tree --write-tree "$base" "$head"); then
    echo "Refusing an unmergeable review" >&2
    exit 1
fi
[[ $tree =~ ^[0-9a-f]{40}$ ]]
mkdir "$snapshots" "$snapshots/base" "$snapshots/head" "$snapshots/merged"
git diff --name-only --no-renames -z "$base" "$tree" > "$snapshots/paths"
git diff --binary --no-ext-diff --no-textconv "$base" "$tree" > "$snapshots/change.diff"
for source in base head merged; do
    revision=$base
    if [[ $source == head ]]; then revision=$head; fi
    if [[ $source == merged ]]; then revision=$tree; fi
    git read-tree "$revision"
    git --work-tree="$snapshots/$source" checkout-index -a
done
# Overlay only the changed test blobs on the base index, never on a writable agent tree.
git read-tree "$base"
while IFS= read -r -d '' path; do
    if [[ $path =~ (^|/)(tests?|__tests__|spec)/|(^|/)test_[^/]+[.]py$|([.](test|spec)|_test|_spec|Test|Tests)[.][[:alnum:]]+$ ]]; then
        entry=$(git --literal-pathspecs ls-tree "$tree" -- "$path")
        # Never overlay links, submodules, directories or deletions.
        if [[ $entry == "100644 blob "* || $entry == "100755 blob "* ]]; then
            git --literal-pathspecs ls-tree -z "$tree" -- "$path" | git update-index -z --index-info
        fi
    fi
done < "$snapshots/paths"
git diff --cached --binary --no-renames --no-ext-diff --no-textconv "$tree" > "$snapshots/parent.diff"
mkdir "$snapshots/parent"
git --work-tree="$snapshots/parent" checkout-index -a
cp -a "$snapshots/merged/." "$work/"
chmod -R a+rX,a-w "$snapshots"
