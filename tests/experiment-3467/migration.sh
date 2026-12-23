#!/usr/bin/env bash
# migration.sh DB: apply up.sql and down.sql to a copy of DB, a made-up server with packed-size history.
# The schema and every row must be the same afterwards, and down.sql must refuse while a block still holds history.
set -euo pipefail
cd "$(dirname "$0")"
copy=exp3467_migration bin=target/debug
dropdb --if-exists $copy 2>/dev/null; createdb -T "$1" $copy
psql -qX -d $copy -c 'DROP TABLE IF EXISTS packed_history'
sql() { psql -qXAt -v ON_ERROR_STOP=1 -d $copy "$@"; }
state() {
  pg_dump -s --restrict-key=x -d $copy | sha256sum
  for table in event_store community_facts operational_audit_log events xp_awards rollback_journal; do
    sql -c "SELECT '$table', count(*), md5(string_agg(t::text, E'\n' ORDER BY t::text)) FROM $table t"
  done
}
guild=$(sql -c 'SELECT min(guild_id) FROM event_store') first=$(sql -c 'SELECT min(event_time)::date FROM event_store')
before=$(state)

sql -f up.sql; sql -f down.sql
[ "$(state)" = "$before" ] || { echo "FAIL up then down changed something"; exit 1; }
echo "ok   up then down leaves the same schema and rows"

$bin/packer primer exp3467_primer $copy
$bin/packer pack $copy "$guild" "$first" "$(date -u -d "$first + 10 days" +%F)" 5 live
if sql -f down.sql 2>/dev/null; then echo "FAIL down.sql threw packed history away"; exit 1; fi
[ "$(sql -c "SELECT count(DISTINCT first_day) FROM packed_history WHERE guild_id <> ''")" = 2 ]
echo "ok   down refuses while blocks hold history, and keeps them"

$bin/packer unpack $copy "$guild" >/dev/null; sql -f down.sql
[ "$(state)" = "$before" ] || { echo "FAIL up, pack, unpack, down changed something"; exit 1; }
echo "ok   up, pack, unpack, down leaves the same schema and rows"
dropdb $copy
