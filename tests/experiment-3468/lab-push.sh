#!/usr/bin/env bash
# lab-push.sh <commit> <change> [lab.py options]: run that commit's whole CI on the lab branch
# as if the change were a pull request. It force-pushes that branch on origin, over what is there.
# Run it in the root of a clone made for this: it resets the checkout.
# Changes: script (nothing the Rust jobs read), bot (one Rust line), page (a table row a Rust test
# needs), or probe-<layout>-<fail|pass> with a layout of probe.sh.
set -euo pipefail
commit=$1 change=$2 tools=$(mktemp -d) branch=experiment/ci-time-3468-lab
shift 2
trap 'rm -rf "$tools"' EXIT
# In that clone, the checkout below can delete these files or replace them with older ones.
cp "$(dirname "$(realpath "$0")")"/{lab.py,probe.sh} "$tools"
git checkout -q -B "$branch" "$commit"
python3 "$tools/lab.py" whole "$@"
[[ $change != probe-data-* ]] || bash "$tools/probe.sh" folder pass
git add -A
git commit -qm "lab: base for $change"
case $change in
  script) echo "# Made-up change for a timing run." >> scripts/ci/flake_ledger.py ;;
  bot) echo "// Made-up change for a timing run." >> crates/bot/src/main.rs ;;
  page) sed -i '/^| `two_bot_gateway_reconnects_total`/d' docs/metrics.md ;;
  probe-*) IFS=- read -r _ layout result <<< "$change"; bash "$tools/probe.sh" "$layout" "$result" ;;
  *) exit 2 ;;
esac
git add -A
git commit -qm "lab: $change on $(git rev-parse --short "$commit") $*"
git push -qf origin "HEAD:$branch"
