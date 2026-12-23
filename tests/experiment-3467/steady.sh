#!/usr/bin/env bash
# steady.sh SEED PRIMER_DB: the same rows arrive one day at a time, and each night runs a plain VACUUM, as autovacuum
# does. The packed copies also pack each day once it is three days old. Plain VACUUM reuses space and gives none back,
# so this shows whether the packed layout really stops growing or only looks small after VACUUM FULL. One packed copy
# also rebuilds the indexes of two tables every eighth night: a row that stays keeps its whole index page alive.
# Prints: day, then bytes of the history tables and blocks for today, packed, and packed with index rebuilds.
set -euo pipefail
cd "$(dirname "$0")"
seed=$1 primer=$2 bin=target/debug days=24
sides=(today packed rebuilt)
mkdir -p work
first=$(date -u -d '80 days ago' +%F)
day() { date -u -d "$first + $1 days" +%F; }
tables="event_store community_facts operational_audit_log events xp_awards rollback_journal"

from=exp3467_days
dropdb --if-exists $from 2>/dev/null; createdb $from
TWO_DATABASE_TLS=local-only $bin/replay "postgres://$PGUSER@127.0.0.1:$PGPORT/$from" "$first" 2000 $((days * 2000)) "$seed" >/dev/null 2>&1
psql -qX -v ON_ERROR_STOP=1 -d $from -f clock.sql
guild=$(psql -qXAt -d $from -c 'SELECT min(guild_id) FROM event_store')
for side in "${sides[@]}"; do
  dropdb --if-exists "exp3467_days_$side" 2>/dev/null; createdb -T $from "exp3467_days_$side"
  psql -qX -d "exp3467_days_$side" -c "TRUNCATE ${tables// /, }"
done
for side in packed rebuilt; do $bin/packer primer "$primer" "exp3467_days_$side"; done

for ((d = 0; d < days; d++)); do
  for table in $tables; do
    case $table in
      event_store) at=event_time ;;
      rollback_journal) at=recorded_at ;;
      *) at=occurred_at::timestamptz ;;
    esac
    psql -qX -d $from -c "\\copy (SELECT * FROM $table WHERE $at >= '$(day $d)' AND $at < '$(day $((d + 1)))' ORDER BY $at) TO '$PWD/work/day.copy'"
    for side in "${sides[@]}"; do psql -qX -d "exp3467_days_$side" -c "\\copy $table FROM '$PWD/work/day.copy'"; done
  done
  for side in packed rebuilt; do
    [ $d -lt 3 ] || $bin/packer pack "exp3467_days_$side" "$guild" "$(day $((d - 3)))" "$(day $((d - 2)))" 1 live
  done
  printf '%s' "$((d + 1))"
  for side in "${sides[@]}"; do
    psql -qX -d "exp3467_days_$side" -c 'VACUUM ANALYZE'
    if [ "$side" = rebuilt ] && [ $((d % 8)) = 7 ]; then
      for table in community_facts events; do psql -qX -d "exp3467_days_$side" -c "REINDEX TABLE CONCURRENTLY $table"; done
    fi
    printf '\t%s' "$(psql -qXAt -d "exp3467_days_$side" -c "SELECT sum(pg_total_relation_size(c.oid)) FROM pg_class c WHERE relname = ANY(string_to_array('$tables packed_history', ' ')) AND relkind = 'r'")"
  done
  echo
done
for side in "${sides[@]}"; do dropdb "exp3467_days_$side"; done; dropdb $from
