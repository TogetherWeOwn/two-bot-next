#!/bin/bash
# Kill the bot at every save and every Discord change of twelve jobs, restart it
# and count what a member sees. Needs PostgreSQL 18 server programs and Linux
# user namespaces. Nothing leaves this machine: the run has no outside network.
#
#   tests/experiment-3465/run.sh OUT_DIR [JOB]
#   CRASH_TWICE=1    also kill the recovery at each of its own changes
#   CRASH_LATE=1     start the bot again only ten minutes after the kill
#   CRASH_HISTORY=nonce|empty|denied
#                    return the nonce in history, or hide the history as for a
#                    bot without Read Message History or without View Channel
#   DISCORD_TESTS, BOT_TESTS  run these saved test programs instead of building
set -euo pipefail
cd "$(dirname "$0")/../.."
mkdir -p "$1"
out=$(realpath "$1")
export JOB=${2:-}

# Cargo prints a full path when its build folder is outside the checkout.
built() { realpath "$(sed -n 's/.*Executable.*(\(.*\))$/\1/p' | tail -1)"; }
export DISCORD_TESTS=${DISCORD_TESTS:-$(cargo test -p two-bot-discord \
  --features db,two-bot-core/db --locked --no-run --test crash_recovery 2>&1 | built)}
export BOT_TESTS=${BOT_TESTS:-$(cargo test -p two-bot --bin two-bot \
  --features two-bot-core/db --locked --no-run 2>&1 | built)}

data=$(mktemp -d /dev/shm/crash-recovery.XXXXXX)
trap 'rm -rf "$data"' EXIT
export CRASH_REPORT_DIR=$out DATA=$data CRASH_TWICE=${CRASH_TWICE:-0}
unshare --user --net --map-current-user --keep-caps bash -euo pipefail -c '
  ip link set lo up
  programs=/usr/lib/postgresql/18/bin
  "$programs/initdb" -D "$DATA/db" -U agent_test -A trust -N >/dev/null
  "$programs/pg_ctl" -D "$DATA/db" -w -l "$DATA/log" -o "-c listen_addresses=127.0.0.2 \
    -c unix_socket_directories= -c fsync=off -c max_connections=300" start >/dev/null
  trap "$programs/pg_ctl -D $DATA/db -m immediate stop >/dev/null" EXIT
  "$programs/createdb" -h agent-testdb -U agent_test two_bot_test_ci
  export TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci
  "$DISCORD_TESTS" $JOB & discord=$!
  "$BOT_TESTS" "crash_recovery::$JOB" & bot=$!
  status=0
  wait $discord || status=1
  wait $bot || status=1
  exit $status
' || echo "Some jobs ended outside what their test allows." >&2
head -qn1 "$out"/*.tsv
