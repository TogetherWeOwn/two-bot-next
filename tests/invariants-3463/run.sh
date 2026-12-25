#!/usr/bin/env bash
# Prove the rules, replay the broken ones, and compare with today's tests.
#
#   run.sh check OUT      every rule in claims.tsv against this checkout, 10 to 15 minutes after the first build
#   run.sh suite OUT      today's whole test suite against this checkout, or against the one in $TREE
#   run.sh compare OUT    one slip per rule: which does today's suite notice, which do the new checks notice?
#
# Use a disposable machine with Docker, Rust, Node 22+, Python 3.12+ and psql. The script adds `agent-testdb` to
# /etc/hosts, replaces a container named invariants-3463-db and installs Kani. It writes only below work/ and OUT.
set -uo pipefail
HERE=$(realpath "$(dirname "$0")")
ROOT=$(realpath "${TREE:-$HERE/../..}")
WORK=$HERE/work
[ $# = 2 ] || { sed -n '3,10p' "$0"; exit 2; }
mkdir -p "$2" "$WORK"
OUT=$(realpath "$2")
KANI=0.69.0

# The same settings as the Test job in .github/workflows/ci.yml.
DB=postgres://agent_test:@agent-testdb:5432
export GITHUB_ACTIONS=true CARGO_TERM_COLOR=never CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export TWO_CUSTOM_COMMAND_TEST_CI=1 TWO_AUTOMATION_TRANSFER_TEST_CI=1 TWO_LFG_TESTDB_CI=1 TWO_DATABASE_TLS=local-only
export TWO_GATEWAY_TEST_DATABASE_URL=postgresql://agent_test@localhost:5432/agent_test
export TWO_TEST_DATABASE_URL=$DB/two_bot_test_ci TWO_RSVP_RUNTIME_TEST_DATABASE_URL=$DB/two_bot_test_ci
export TWO_BOT_TEST_DATABASE_URL=$DB/two_next_backup_ci PAPERCLIP_RUN_SCRATCH_DIR=$WORK/scratch
ALL=(--workspace --features two-bot-core/db --locked)

database() {
  grep -q agent-testdb /etc/hosts || echo '127.0.0.1 agent-testdb' | sudo tee -a /etc/hosts
  docker rm -f invariants-3463-db
  docker run -d --name invariants-3463-db --network host -e POSTGRES_USER=agent_test -e POSTGRES_DB=agent_test \
    -e POSTGRES_HOST_AUTH_METHOD=trust --tmpfs /var/lib/postgresql:rw,size=2g \
    postgres:18.6@sha256:5a5a84b19854a9ffaa54082c166ff4ec27473a361e496e5ea167f298f2da9722 -c max_connections=300
  until psql -h localhost -U agent_test -c 'select 1'; do sleep 1; done
  for name in two_bot_test_ci two_next_backup_ci two_next_backup_publication_ci; do
    createdb -h localhost -U agent_test "$name"
  done
}
# What CI does before its tests, for the tree in the current directory.
prepare() {
  database
  [ -d wrangler/node_modules ] || npm ci --prefix wrangler --ignore-scripts --no-audit --no-fund
  python3 scripts/generate_command_reference.py --verify-lifecycle
  python3 tests/gateway_lifecycle/prepare.py --prepare
}
# "name<TAB>ok" or "name<TAB>FAILED" for every test in the given logs. A test that never finished has failed.
verdicts() {
  awk '
    / \.\.\. (ok|FAILED)$/ && /^test / { result = $NF; sub(/^test /, ""); sub(/ \.\.\. [^ ]*$/, ""); done[$0]; print $0 "\t" result }
    / has been running for over 60 seconds$/ { sub(/^test /, ""); sub(/ has been running .*/, ""); slow[$0] }
    END { for (name in slow) if (!(name in done)) print name "\tFAILED" }' "$@" | LC_ALL=C sort -u
}
failed() { verdicts "$@" | awk -F'\t' '$2 == "FAILED" { print $1 }'; }

# The real source files plus one proof module each, as a small crate. With a slip and its file, only the proofs of
# that file run.
proofs() {
  local crate=$WORK/proofs music=$ROOT/crates/music-core/src only=() name
  rm -rf "$crate/src" && mkdir -p "$crate/src"
  printf '[package]\nname = "proofs"\nversion = "0.0.0"\nedition = "2021"\n[workspace]\n[dependencies]\nserde = { version = "1", features = ["derive"] }\n' > "$crate/Cargo.toml"
  for name in lease occupancy timers; do
    echo "pub mod $name;" >> "$crate/src/lib.rs"
    cp "$music/$name.rs" "$crate/src/"
    if [[ ${2:-} == */$name.rs ]]; then
      python3 "$HERE/mutants.py" swap "$1" "$crate/src/$name.rs"
      only=(--harness "$name::")
    fi
    cat "$HERE/proofs/$name.rs" >> "$crate/src/$name.rs"
  done
  # No solver finishes this multiplication. `next_multiple` in proofs/occupancy.rs says why the swap is safe.
  perl -0pi -e 's/let slots = (now\.saturating_sub\(self\.started\)) \/ RECONCILE;(.*?)slots\.saturating_add\(1\)\.saturating_mul\(RECONCILE\)/let ran = $1;$2proofs::next_multiple(ran)/s or die "occupancy.rs changed\n"' \
    "$crate/src/occupancy.rs" || return
  (cd "$crate" && cargo kani -Z stubbing --output-format terse "${only[@]}")
}
proved() {
  sed -nE 's/^Checking harness (.*::)?([a-z0-9_]+)\.\.\.$/\2/p; s/^VERIFICATION:- (SUCCESSFUL|FAILED).*/\1/p' "$1" |
    paste - - | sed -E 's/SUCCESSFUL/ok/' | LC_ALL=C sort
}

check() {
  if [[ $(cargo kani --version 2> /dev/null) != *"$KANI"* ]]; then
    cargo install --locked kani-verifier --version "$KANI" > "$OUT/kani-setup.log" 2>&1
    cargo kani setup >> "$OUT/kani-setup.log" 2>&1
  fi
  database > "$OUT/database.log" 2>&1
  proofs > "$OUT/proofs.log" 2>&1 &
  cd "$HERE" || exit
  cargo test --no-fail-fast --test holds --test holds_db -- --show-output > "$OUT/holds.log" 2>&1
  cargo test --no-fail-fast --test broken --test broken_db > "$OUT/broken.log" 2>&1

  # The sticky trace needs private bot code, so it runs as one more test in a copy of the bot.
  rm -rf "$WORK/replay" && mkdir -p "$WORK/replay"
  git -C "$ROOT" archive HEAD | tar -x -C "$WORK/replay"
  cat "$HERE/proofs/sticky_replay.rs" >> "$WORK/replay/crates/bot/src/sticky_uncertain_acceptance_tests.rs"
  (cd "$WORK/replay" && cargo test --features two-bot-core/db --locked -p two-bot --bin two-bot \
    sticky_ends_up_below_the_last_message) > "$OUT/replay.log" 2>&1
  wait

  { verdicts "$OUT/holds.log" "$OUT/broken.log" "$OUT/replay.log" | sed 's/^.*:://'; proved "$OUT/proofs.log"; } |
    LC_ALL=C sort > "$OUT/verdicts.tsv"
  grep -h '^COVERED' "$OUT/holds.log" | cut -f2- | LC_ALL=C sort > "$OUT/covered.tsv"
  python3 "$HERE/report.py" "$OUT" | tee "$OUT/summary.txt"
  exit "${PIPESTATUS[0]}"
}

# Today's tests, as CI runs them. $1 is the log prefix, $2 stops after the unit tests when one fails.
unit() {
  mkdir -p "$PAPERCLIP_RUN_SCRATCH_DIR"
  cargo test "${ALL[@]}" --no-fail-fast --lib --bins -- --skip ticket_runtime::cursor_budget \
    --skip settings_jobs::tests::ops_overrides_acceptance_tests:: > "$1-unit.log" 2>&1
  {
    cargo test "${ALL[@]}" --bin two-bot settings_jobs::tests::ops_overrides_acceptance_tests:: -- --test-threads=1
    cargo test "${ALL[@]}" --lib voice_rooms::tests::name_filter_acceptance -- --test-threads=1
    cargo test "${ALL[@]}" --bin two-bot ticket_runtime::cursor_budget -- --test-threads=1
  } >> "$1-unit.log" 2>&1
}
integration() {
  cargo test "${ALL[@]}" --no-fail-fast --test '*' -- \
    --skip cli_write_failure_and_crash_never_publish_prune_or_upload_a_partial_dump \
    --skip seeded_aggregates_render_exactly_guild_scoped_and_read_only \
    --skip uses_one_above_i32_max_saturates_and_write_proceeds --skip uses_u64_max_saturates_at_i32_max \
    --skip saturated_write_warns_with_identifiers_and_no_raw_counter \
    --skip normal_uses_round_trip_byte_identical --skip exact_i32_max_writes_without_saturation_warn \
    > "$1-integration.log" 2>&1
  cargo test "${ALL[@]}" --test invite_uses_saturation_acceptance -- --test-threads=1 >> "$1-integration.log" 2>&1
}

suite() {
  cd "$ROOT" || exit
  git rev-parse HEAD > "$OUT/commit"
  prepare > "$OUT/prepare.log" 2>&1
  unit "$OUT/rust"
  integration "$OUT/rust"
  cargo test "${ALL[@]}" --doc > "$OUT/rust-doc.log" 2>&1
  npm test --prefix wrangler > "$OUT/worker.log" 2>&1
  echo "worker exit $?" > "$OUT/other.txt"
  python3 scripts/ci/run_script_tests.py > "$OUT/scripts.log" 2>&1
  echo "scripts exit $?" >> "$OUT/other.txt"
  for part in unit integration doc; do
    echo "$part: $(verdicts "$OUT/rust-$part.log" | grep -c 'ok$') pass, $(failed "$OUT/rust-$part.log" | wc -l) fail"
  done | tee -a "$OUT/other.txt"
  git status --porcelain > "$OUT/leftovers.txt"
}

# Both sides get the same treatment. The slips are switched on in groups that never share a source file, and
# everything runs once per group. Then every test that failed runs again with each slip alone and with none.
compare() {
  local planted=$WORK/planted group slip rule file members log
  rm -rf "$planted" && mkdir -p "$planted"
  git -C "$ROOT" archive HEAD | tar -x -C "$planted"
  python3 "$HERE/mutants.py" list > "$OUT/slips.tsv"
  python3 "$HERE/mutants.py" plant "$planted" || exit
  cd "$planted" || exit
  git init -q . && git add -A && git -c user.name=x -c user.email=x@example.invalid commit -qm planted
  active clean
  # A slip can make a test run forever, and the music worker ignores a normal stop. No step of the clean tree takes this long.
  export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='timeout -s KILL 600'
  prepare > "$OUT/prepare.log" 2>&1
  cargo test "${ALL[@]}" --lib --bins --test '*' --no-run > "$OUT/build.log" 2>&1 || exit
  (new_tests --no-run) >> "$OUT/build.log" 2>&1 || exit

  python3 "$HERE/mutants.py" groups > "$OUT/groups.tsv"
  for group in $(cut -f1 "$OUT/groups.tsv" | uniq); do
    log=$OUT/group-$group
    members=$(awk -F'\t' -v g="$group" '$1 == g { print $2 }' "$OUT/groups.tsv" | paste -sd,)
    active "$members"
    fresh && unit "$log-old"
    fresh && integration "$log-old"
    fresh && (new_tests --no-fail-fast) > "$log-new.log" 2>&1
    failed "$log-old-unit.log" "$log-old-integration.log" > "$log-old-failed.txt"
    failed "$log-new.log" > "$log-new-failed.txt"
    printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$group" "$members" "$(verdicts "$log"-old-*.log | wc -l)" \
      "$(wc -l < "$log-old-failed.txt")" "$(verdicts "$log-new.log" | wc -l)" "$(wc -l < "$log-new-failed.txt")" \
      >> "$OUT/runs.tsv"
    active clean
    again "$log" "$log-clean"
    while IFS=$'\t' read -r _ slip rule file; do
      active "$slip"
      again "$log" "$OUT/$slip" < /dev/null
      if [[ $file =~ lease|occupancy|timers|none ]]; then
        proofs "$slip" "$file" > "$OUT/$slip-proofs.log" 2>&1 < /dev/null
        proved "$OUT/$slip-proofs.log" | awk -F'\t' '$2 == "FAILED" { print $1 }' >> "$OUT/$slip-new.txt"
      fi
      for side in old new; do
        LC_ALL=C comm -23 <(LC_ALL=C sort "$OUT/$slip-$side.txt") <(LC_ALL=C sort "$log-clean-$side.txt") |
          sed 's/^.*:://' | paste -sd, > "$OUT/$slip-$side-caught.txt"
      done
      printf '%s\t%s\t%s\t%s\n' "$slip" "$rule" "$(cat "$OUT/$slip-old-caught.txt")" \
        "$(cat "$OUT/$slip-new-caught.txt")" | tee -a "$OUT/compare.tsv"
    done < <(awk -F'\t' -v g="$group" '$1 == g' "$OUT/groups.tsv")
  done
  rm -f /tmp/inv-mutant
}
active() { printf %s "$1" > /tmp/inv-mutant; }
# A failed test leaves its database behind, and enough of those fill the disk.
fresh() { database > /dev/null 2>&1; }
new_tests() { cd tests/invariants-3463 && cargo test --test holds --test holds_db "$@"; }
# Run the failed tests of group $1 again and list those that fail in $2-old.txt and $2-new.txt.
again() {
  local names
  : > "$2-old.txt" && : > "$2-new.txt"
  mapfile -t names < "$1-old-failed.txt"
  if [ "${#names[@]}" != 0 ]; then
    fresh
    cargo test "${ALL[@]}" --no-fail-fast --lib --bins --test '*' -- --exact "${names[@]}" > "$2-old.log" 2>&1
    failed "$2-old.log" > "$2-old.txt"
  fi
  mapfile -t names < "$1-new-failed.txt"
  if [ "${#names[@]}" != 0 ]; then
    fresh
    (new_tests --no-fail-fast -- --exact "${names[@]}") > "$2-new.log" 2>&1
    failed "$2-new.log" > "$2-new.txt"
  fi
}

case $1 in
  check | suite | compare) "$1" ;;
  *) sed -n '3,10p' "$0"; exit 2 ;;
esac
