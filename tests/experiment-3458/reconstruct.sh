#!/usr/bin/env bash
# Builds the two versions that the report compares, OUTDIR/base and
# OUTDIR/head. The head is the base commit plus the four deletions. It leaves out
# the changes of #3482, which #3493 and #3494 are built on.
#
# usage: reconstruct.sh OUTDIR [REPOSITORY]
set -euo pipefail

out=$(realpath -m "$1") repository=${2:-https://github.com/TogetherWeOwn/two-bot-next.git}
base=8110ad0bb32121f2327debb3cb2e1b23f9cb24bd
retention=2faea58ab45b1aa2560b1727130036f4b4a79098 # the commit of #3482 that #3493 and #3494 build on
cuts=(
  "$retention 6519fc18202ec3c1f958410cce99e2eddc095296" # #3493
  "$retention 42be19552993f927b58e6458c58ed508c8722ae7" # #3494
  "$base 4130f37a8e4490d49fb47902c391fba22b07a734" # #3495
  "$base 645865b430075b13b4cb7646e710b3db45069e00" # #3496
)
tree=0242187c83f2d68b48adc1d518268f71cd522bda

mkdir -p "$out"
for side in base head; do
  git init -q "$out/$side"
  git -C "$out/$side" fetch -q --no-tags --depth 1 "$repository" "$base"
  git -C "$out/$side" checkout -q --detach "$base"
done
cd "$out/head"
for cut in "${cuts[@]}"; do
  read -r from to <<<"$cut"
  git fetch -q --no-tags --depth 1 "$repository" "$from" "$to"
  git diff --binary "$from" "$to" | git apply --index
done
git -c user.name=experiment -c user.email=experiment@example.invalid commit -q -m "base plus the four deletions"
built=$(git rev-parse 'HEAD^{tree}')
[ "$built" = "$tree" ] || { echo "rebuilt $built, but the report measured $tree" >&2; exit 1; }
echo "base $base"
echo "head tree $built, the version the report measured"
git diff --shortstat "$base" HEAD
