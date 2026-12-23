#!/usr/bin/env bash
# growth.sh SEED PRIMER_DB: storage growth for the same 40,000 dispatches, today and packed.
# Growth is a server with 48,000 dispatches minus the same server after its first 8,000, both after VACUUM FULL.
# Prints: seed, layout, table, rows, table bytes, index bytes. Adds to work/bits.tsv what each packed column costs:
# seed, table, column, rows, bytes, bits per row.
set -euo pipefail
cd "$(dirname "$0")"
seed=$1 primer=$2 bin=target/debug
mkdir -p work
# Old enough that the bot's own retention really deletes everything it would ever delete.
first=$(date -u -d '80 days ago' +%F)
day() { date -u -d "$first + $1 days" +%F; }

sizes() { # DB
  psql -qX -d "$1" -c 'VACUUM (FULL, ANALYZE)'
  psql -qXAt -F $'\t' -d "$1" -f sizes.sql
}
pack() { # DB SCOPE
  $bin/packer pack "$1" "$guild" "$first" "$(day 2)" 1 "$2"
  $bin/packer pack "$1" "$guild" "$(day 2)" "$(day 22)" 10 "$2"
}
for part in base:8000 full:48000; do
  db=exp3467_s${seed}_${part%:*}
  dropdb --if-exists "$db" 2>/dev/null; createdb "$db"
  TWO_DATABASE_TLS=local-only $bin/replay "postgres://$PGUSER@127.0.0.1:$PGPORT/$db" "$first" 4000 "${part#*:}" "$seed" >/dev/null 2>&1
  psql -qX -v ON_ERROR_STOP=1 -d "$db" -f clock.sql
  [ "$(psql -qXAt -d "$db" -c 'SELECT count(*) FROM event_store')" = "${part#*:}" ] || { echo "the replay lost events" >&2; exit 1; }
done
guild=$(psql -qXAt -d "$db" -c 'SELECT min(guild_id) FROM event_store')

# layout, what to pack (or -), retention policy to run after (or -)
while read -r layout scope policy; do
  for part in base full; do
    from=exp3467_s${seed}_$part copy=exp3467_s${seed}_copy
    dropdb --if-exists "$copy" 2>/dev/null; createdb -T "$from" "$copy"
    if [ "$scope" != - ]; then
      $bin/packer primer "$primer" "$copy"
      if [ "$layout $part" = "packed full" ]; then
        $bin/packer meter "$copy" "$guild" "$(day 2)" "$(day 12)" | sed "s/^/$seed\t/" >> work/bits.tsv
      fi
      pack "$copy" "$scope"
    fi
    if [ "$policy" != - ]; then
      $bin/packer expire "$copy" "$guild" "$policy"
      # Rows that were unpacked for retention, and that it kept, go back into their blocks.
      [ "$scope" = - ] || pack "$copy" "$scope"
    fi
    sizes "$copy" | sed "s/^/$part\t/"
    dropdb "$copy"
  done | awk -F'\t' -v OFS='\t' -v seed="$seed" -v layout="$layout" '
    { sign = $1 == "full" ? 1 : -1; for (i = 3; i <= 5; i++) sum[$2, i] += sign * $i; names[$2] }
    END { for (t in names) if (sum[t, 3] || sum[t, 4] || sum[t, 5]) print seed, layout, t, sum[t, 3], sum[t, 4], sum[t, 5] }' | sort
done <<'LAYOUTS'
today - -
packed live -
ceiling ceiling -
today-v12 - v12
packed-v12 live v12
today-old - old
packed-old short-lived old
LAYOUTS
dropdb "exp3467_s${seed}_base"; dropdb "exp3467_s${seed}_full"
