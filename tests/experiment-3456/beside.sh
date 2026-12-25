#!/usr/bin/env bash
# Run a long scenario side by side, one stage for each round and player, in one hold of the timing lock.
# usage: beside.sh <scenario> <rounds>:<first>-<last> <player> ...   (prints the samples)
# The stages start in the order that bench.mjs would use. The idle requests are timed one after another.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
parts=$(mktemp -d "${WORK:?}/beside.XXXX")
trap 'rm -rf "$parts"' EXIT
exec 9>>"${LOCK:=/tmp/experiment-timing.lock}"
flock 9
HELD=$(date -u +%FT%TZ)
export HELD
turn=100
while read -r round player; do
  "$here/run.sh" "$1" "${2%%:*}:$round-$round" 40 "$player" < /dev/null > "$parts/$turn" 9>&- &
  turn=$((turn + 1))
  sleep 1.5 # so that the timed requests come in this order too
done < <(node --input-type=module -e '
  const { orders } = await import(process.argv[1]);
  const [, first, last] = process.argv[3].split(/[:-]/).map(Number);
  const rows = orders(process.argv.slice(4));
  for (let round = first; round <= last; round++) for (const player of rows[round % rows.length]) console.log(round, player);' "$here/orders.mjs" "$@")
wait
cat "$parts"/*
