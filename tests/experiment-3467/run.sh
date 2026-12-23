#!/usr/bin/env bash
# Repeat the whole experiment on a private PostgreSQL 18 that this script starts in work/ and removes again.
#   ./run.sh          everything, about 40 minutes
#   ./run.sh checks   only the checks
#   ./run.sh growth   only the sizes
# PGBIN points at the PostgreSQL 18 programs when they are not on the PATH. The data is made up.
set -euo pipefail
cd "$(dirname "$0")"
what=${1:-all}
export PATH=${PGBIN:-/usr/lib/postgresql/18/bin}:$PATH
export PGHOST=127.0.0.1 PGPORT=${PGPORT:-55467} PGUSER=agent_test PGSSLMODE=disable
mkdir -p work results

cp ../../Cargo.lock .
cargo build
cargo test --no-run

initdb -D work/pg -U agent_test --auth=trust --encoding=UTF8 --locale=C.UTF-8 >/dev/null
trap 'pg_ctl -D work/pg -m immediate stop >/dev/null; rm -rf work' EXIT
pg_ctl -D work/pg -w -l work/pg.log -o "-p $PGPORT -c listen_addresses=127.0.0.1 -c unix_socket_directories= \
  -c fsync=off -c autovacuum=off -c shared_buffers=512MB -c max_connections=100" start >/dev/null

made_up() { # DB FIRST_DAY PER_DAY EVENTS SEED
  createdb "$1"
  TWO_DATABASE_TLS=local-only target/debug/replay "postgres://$PGUSER@127.0.0.1:$PGPORT/$1" "$2" "$3" "$4" "$5" >/dev/null 2>&1
  psql -qX -v ON_ERROR_STOP=1 -d "$1" -f clock.sql
}
# The packer learns the shape of the rows from another made-up server. No measured server uses this seed.
made_up exp3467_primer "$(date -u -d '80 days ago' +%F)" 4000 3000 2

if [ "$what" != growth ]; then
  made_up exp3467_aged "$(date -u -d '55 days ago' +%F)" 200 11000 5
  target/debug/packer primer exp3467_primer exp3467_aged
  ./migration.sh exp3467_aged
  cargo test --test live_code -- --test-threads=1
fi
if [ "$what" != checks ]; then
  for seed in 1 3 4; do ./growth.sh $seed exp3467_primer; done > results/growth.tsv
  mv work/bits.tsv results/bits.tsv
  ./steady.sh 1 exp3467_primer > results/steady.tsv
  awk -f summary.awk results/growth.tsv results/steady.tsv | tee results/summary.txt
fi
