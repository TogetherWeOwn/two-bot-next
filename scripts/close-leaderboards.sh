#!/usr/bin/env bash
# Runs the migration runner given as arguments so that migration 0512 here and
# sql/close_web_leaderboards.sql on the website take effect together, or not at all.
# Without arguments it only finishes a run that was cut off.
#
# Closing one service first would leave the other one showing members who hid there.
# So the website's change is prepared first. Its boards wait on that, and it survives
# a crash. The runner's commit then decides for both.
#
# Needs psql, the runner's database URL, TWO_WEB_MIGRATOR_DATABASE_URL, and a website
# database that allows prepared transactions. See docs/runbook.md,
# "Close the leaderboards on both services".
set -euo pipefail

refuse() { echo "::error::$*" >&2; exit 1; }
closure="$(cd "$(dirname "$0")/.." && pwd)/sql/close_web_leaderboards.sql"
bot_url="${TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL:-${TWO_BOT_STAGING_MIGRATOR_DATABASE_URL:-}}"
web_url="${TWO_WEB_MIGRATOR_DATABASE_URL:-}"
[ -n "$bot_url" ] || refuse "The bot's migrator URL is not set. Nothing changed."
[ -n "$web_url" ] || refuse "TWO_WEB_MIGRATOR_DATABASE_URL is not set. Nothing changed."
if [ "${TWO_DATABASE_TLS:-}" != local-only ]; then
  # psql checks the server's certificate only when told to.
  export PGSSLMODE=verify-full PGSSLROOTCERT=system
  bot_url="$(sed -E 's/sslmode=[a-z-]*&?//' <<<"$bot_url")"
  web_url="$(sed -E 's/sslmode=[a-z-]*&?//' <<<"$web_url")"
fi
bot() { PGOPTIONS='-c role=two_bot_migrator' psql "$bot_url" -XqAt -v ON_ERROR_STOP=1 "$@"; }
web() { psql "$web_url" -XqAt -v ON_ERROR_STOP=1 "$@"; }

# t when every named table carries the whole policy.
closed() {
  echo "select bool_and(relrowsecurity and relforcerowsecurity and exists
      (select from pg_policy where polrelid = pg_class.oid and polname = 'leaderboards_closed'))
    from unnest('{$1}'::regclass[]) named join pg_class on pg_class.oid = named;"
}
# The lock waits for a runner that is still committing.
bot_closed() { { echo "begin; lock table member_levels in access share mode;"; closed public.member_levels,public.member_season_xp,public.voice_seeding_daily; } | bot; }
web_closed() { closed public.rsvps | web; }

finish() {
  local decided prepared
  decided="$(bot_closed)" || refuse "Cannot read whether 0512 applied. If a run was cut off, the website's boards still wait for it. Run this job again."
  prepared="$(web -c "select count(*) from pg_prepared_xacts where gid = 'close-leaderboards' and database = current_database()")" ||
    refuse "Cannot reach the website's database. Run this job again."
  if [ "$decided" = t ]; then
    if [ "$prepared" = 1 ]; then web -c "commit prepared 'close-leaderboards'"; fi
    if [ "$(web_closed)" != t ]; then web --single-transaction -f "$closure"; fi
    echo "The leaderboards are closed on both services."
  else
    if [ "$prepared" = 1 ]; then web -c "rollback prepared 'close-leaderboards'"; fi
    echo "0512 is not applied. The leaderboards are as they were on both services."
  fi
}

# Row security must bind whoever reads a board. The website connects only while it answers,
# so this waits for it. Superusers are members of every role.
bound() { # bot|web, the service's group, its name
  local answer name="$3"
  for _ in {1..150}; do
    answer="$("$1" -c "select case
        when count(*) filter (where login.rolsuper or login.rolbypassrls) > 0 then 'ignored'
        when count(*) filter (where pg_has_role(login.oid, '$2', 'member')) > 0 then 'bound' end
      from pg_stat_activity session join pg_roles login on login.oid = session.usesysid
      where session.datname = current_database() and session.pid <> pg_backend_pid()")"
    case "$answer" in
      bound) return ;;
      ignored) refuse "A login that ignores row security is connected to the $name database. Nothing changed." ;;
    esac
    sleep 0.2
  done
  refuse "No login of $2 connected to the $name database for 30 seconds. Nothing changed."
}

if [ "$#" -eq 0 ]; then finish; exit; fi
finish >/dev/null
if [ "$(bot_closed)" = t ]; then exec "$@"; fi

bound bot two_bot_runtime "bot's"
bound web two_web_app "website's"
[ "$(bot -c "select not (rolsuper or rolbypassrls) from pg_class join pg_roles on pg_roles.oid = relowner
  where pg_class.oid = 'web_v1.voice_seeding_leaderboard'::regclass")" = t ] ||
  refuse "The owner of web_v1.voice_seeding_leaderboard ignores row security. Nothing changed."
[ "$(web -c "select current_setting('max_prepared_transactions')::int > 0")" = t ] ||
  refuse "The website's database does not allow prepared transactions, so the two services cannot close together. Nothing changed."

trap finish EXIT
{ echo "begin;"; cat "$closure"; echo "prepare transaction 'close-leaderboards';"; } | web
# The runner must not outlive this script: it would apply 0512 after "finish" gave up on it.
setpriv --pdeathsig KILL timeout --kill-after=10 300 setpriv --pdeathsig KILL "$@"
