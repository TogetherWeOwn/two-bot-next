#!/usr/bin/env bash
# lab-push.sh <commit> <change> [lab.py options]: run that commit's whole CI on the lab branch
# as if the change were a pull request. Use a clone made for this: it resets the checkout.
# Changes: script (nothing the Rust jobs read), bot (one Rust line), page (a table row a Rust test needs).
set -euo pipefail
commit=$1 change=$2 tool=$(dirname "$(realpath "$0")")/lab.py branch=experiment/ci-time-3468-lab
shift 2
git checkout -q -B "$branch" "$commit"
python3 "$tool" whole "$@"
git add -A
git commit -qm "lab: base for $change"
case $change in
  script) echo "# Made-up change for a timing run." >> scripts/ci/flake_ledger.py ;;
  bot) echo "// Made-up change for a timing run." >> crates/bot/src/main.rs ;;
  page) sed -i '/^| `two_bot_gateway_reconnects_total`/d' docs/metrics.md ;;
  *) exit 2 ;;
esac
git commit -qam "lab: $change on $(git rev-parse --short "$commit") $*"
git push -qf origin "HEAD:$branch"
