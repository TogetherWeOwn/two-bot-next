#!/usr/bin/env bash
# The idle scenario in one hold of the shared timing lock. usage: idle.sh <player> <player> <player>   (prints the samples)
# Eighteen stages wait side by side, one for each of six rounds and three players. Their requests are timed one after
# another, and the rounds use every order of the players.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
parts=$(mktemp -d "${WORK:?}/idle.XXXX")
trap 'rm -rf "$parts"' EXIT
exec 9>>"${LOCK:=/tmp/experiment-timing.lock}"
flock 9
HELD=$(date -u +%FT%TZ)
export HELD
round=0 turn=10
for order in "$1 $2 $3" "$1 $3 $2" "$2 $1 $3" "$2 $3 $1" "$3 $1 $2" "$3 $2 $1"; do
  for player in $order; do
    "$here/run.sh" idle "6:$round-$round" 40 "$player" > "$parts/$turn" 9>&- &
    turn=$((turn + 1))
    sleep 1.5 # so that the timed requests come in this order too
  done
  round=$((round + 1))
done
wait
cat "$parts"/*
