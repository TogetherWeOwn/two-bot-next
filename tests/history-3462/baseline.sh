#!/usr/bin/env bash
# Does today's test suite notice one old bug?
#
#   baseline.sh FIX|clean OUT
#
# OUT/verdict gets one of: caught, tests-do-not-build, production-does-not-build, only-ignored-tests, missed.
# Use a disposable machine with Docker, Rust, Node 22+, Python and psql. The script rewrites tracked files in
# this checkout, adds `agent-testdb` to /etc/hosts, and replaces a container named history-3462-db.
set -uo pipefail
PIN=${PIN:-8110ad0bb32121f2327debb3cb2e1b23f9cb24bd}
FIX=$1
mkdir -p "$2"
OUT=$(realpath "$2")
HERE=$(realpath "$(dirname "$0")")
cd "$HERE/../.." || exit

# The same settings as the Test job in .github/workflows/ci.yml.
DB=postgres://agent_test:@agent-testdb:5432
export GITHUB_ACTIONS=true CARGO_TERM_COLOR=never CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export TWO_CUSTOM_COMMAND_TEST_CI=1 TWO_AUTOMATION_TRANSFER_TEST_CI=1 TWO_LFG_TESTDB_CI=1 TWO_DATABASE_TLS=local-only
export TWO_GATEWAY_TEST_DATABASE_URL=postgresql://agent_test@localhost:5432/agent_test
export TWO_TEST_DATABASE_URL=$DB/two_bot_test_ci TWO_RSVP_RUNTIME_TEST_DATABASE_URL=$DB/two_bot_test_ci
export TWO_BOT_TEST_DATABASE_URL=$DB/two_next_backup_ci PAPERCLIP_RUN_SCRATCH_DIR=$OUT/scratch
# Only `#[ignore]` tests read these two.
export TEST_DATABASE_URL=$DB/agent_test MEMBER_TESTDB=agent-testdb
ALL=(--workspace --features two-bot-core/db --locked)

database() {
  grep -q agent-testdb /etc/hosts || echo '127.0.0.1 agent-testdb' | sudo tee -a /etc/hosts
  docker rm -f history-3462-db
  docker run -d --name history-3462-db --network host -e POSTGRES_USER=agent_test -e POSTGRES_DB=agent_test \
    -e POSTGRES_HOST_AUTH_METHOD=trust --tmpfs /var/lib/postgresql:rw,size=2g \
    postgres:18.6@sha256:5a5a84b19854a9ffaa54082c166ff4ec27473a361e496e5ea167f298f2da9722 -c max_connections=300
  until psql -h localhost -U agent_test -c 'select 1'; do sleep 1; done
  for name in two_bot_test_ci two_next_backup_ci two_next_backup_publication_ci; do
    createdb -h localhost -U agent_test "$name"
  done
}
tree() {
  git checkout -q -f "$PIN" -- .
  [ "$1" = clean ] || python3 -B "$HERE/reintroduce.py" "$1" "$PIN" .
}
failed() { grep -E '^test .* \.\.\. FAILED' "$@" | sed -E 's/^test (.*) \.\.\. FAILED/\1/' | LC_ALL=C sort -u; }
finish() {
  git checkout -q -f "$PIN" -- .
  echo "$FIX $*" | tee "$OUT/verdict"
  exit
}
# judge NAMES VERDICT FLAGS... finishes with VERDICT when a test listed in NAMES fails three more times on the
# faulty tree and never on the clean one.
judge() {
  local names side run name
  mapfile -t names < "$1"
  [ "${#names[@]}" = 0 ] && return
  for side in clean "$FIX"; do
    tree "$side" > /dev/null
    for run in 1 2 3; do
      cargo test "${ALL[@]}" --no-fail-fast --lib --bins --test '*' -- --exact "${names[@]}" "${@:3}" \
        > "$OUT/again-$side-$run.log" 2>&1
    done
  done
  for name in "${names[@]}"; do
    [ "$(grep -lxF "test $name ... FAILED" "$OUT/again-$FIX-"*.log | wc -l)" = 3 ] &&
      ! grep -qxF "test $name ... FAILED" "$OUT/again-clean-"*.log && echo "$name"
  done > "$OUT/caught-by.txt"
  [ -s "$OUT/caught-by.txt" ] && finish "$2" by "$(wc -l < "$OUT/caught-by.txt")" of "${#names[@]}" failing tests
}

tree "$FIX" > "$OUT/faulty-files.txt" || finish does-not-reverse
if ! cargo test "${ALL[@]}" --lib --bins --test '*' --no-run > "$OUT/build.log" 2>&1; then
  grep -qE 'could not compile .*\((lib|bin "[^"]*")\)' "$OUT/build.log" && finish production-does-not-build
  finish tests-do-not-build
fi

rm -rf "$PAPERCLIP_RUN_SCRATCH_DIR"
mkdir -p "$PAPERCLIP_RUN_SCRATCH_DIR"
database > "$OUT/database.log" 2>&1
python3 tests/gateway_lifecycle/prepare.py --prepare > "$OUT/prepare.log" 2>&1
cargo test "${ALL[@]}" --no-fail-fast --lib --bins -- --skip ticket_runtime::cursor_budget \
  --skip settings_jobs::tests::ops_overrides_acceptance_tests:: > "$OUT/unit.log" 2>&1
failed "$OUT/unit.log" > "$OUT/unit-failed.txt"
judge "$OUT/unit-failed.txt" caught --test-threads=4

tree "$FIX" > /dev/null
{
  cargo test "${ALL[@]}" --bin two-bot settings_jobs::tests::ops_overrides_acceptance_tests:: -- --test-threads=1
  cargo test "${ALL[@]}" --lib voice_rooms::tests::name_filter_acceptance -- --test-threads=1
  cargo test "${ALL[@]}" --bin two-bot ticket_runtime::cursor_budget -- --test-threads=1
  cargo test "${ALL[@]}" --no-fail-fast --test '*' -- \
    --skip cli_write_failure_and_crash_never_publish_prune_or_upload_a_partial_dump \
    --skip seeded_aggregates_render_exactly_guild_scoped_and_read_only \
    --skip uses_one_above_i32_max_saturates_and_write_proceeds --skip uses_u64_max_saturates_at_i32_max \
    --skip saturated_write_warns_with_identifiers_and_no_raw_counter \
    --skip normal_uses_round_trip_byte_identical --skip exact_i32_max_writes_without_saturation_warn
  cargo test "${ALL[@]}" --test invite_uses_saturation_acceptance -- --test-threads=1
} > "$OUT/integration.log" 2>&1
failed "$OUT/integration.log" > "$OUT/integration-failed.txt"
judge "$OUT/integration-failed.txt" caught --test-threads=4

tree "$FIX" > /dev/null
[ -d wrangler/node_modules ] || npm ci --prefix wrangler --ignore-scripts --no-audit --no-fund > "$OUT/npm-ci.log" 2>&1
npm test --prefix wrangler > "$OUT/worker.log" 2>&1 || finish caught by the Worker tests
python3 scripts/ci/run_script_tests.py > "$OUT/scripts.log" 2>&1 || finish caught by the script tests
cargo test "${ALL[@]}" --doc > "$OUT/doc.log" 2>&1 || finish caught by the documentation tests

# No workflow runs the `#[ignore]` tests. They need the same database. Some fail on clean main too.
database > "$OUT/database.log" 2>&1
cargo test "${ALL[@]}" --no-fail-fast --lib --bins --test '*' -- --ignored --test-threads=1 \
  --skip regenerate_reference_docs > "$OUT/ignored.log" 2>&1
failed "$OUT/ignored.log" > "$OUT/ignored-failed.txt"
[ "$FIX" = clean ] && finish passed, with "$(wc -l < "$OUT/ignored-failed.txt")" ignored tests failing
LC_ALL=C comm -23 "$OUT/ignored-failed.txt" "$HERE/evidence/ignored-clean.txt" > "$OUT/ignored-new.txt"
judge "$OUT/ignored-new.txt" only-ignored-tests --ignored --test-threads=1
finish missed
