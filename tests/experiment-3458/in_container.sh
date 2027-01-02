#!/usr/bin/env bash
# The part of coverage.sh that runs inside a Rust container, in the checkout.
#
# usage: in_container.sh build | tests RUN default | tests RUN opt-in | report
set -euo pipefail

# Programs that a test starts with an empty environment write their profile to
# the current folder. Other containers may be deleting files here too.
trap 'find crates -name "default_*.profraw" -delete || true; chown -R "$OWNER" /out /target docs/generated || true' EXIT
git config --global --add safe.directory "$PWD"
apt-get update -qq
apt-get install -y -qq --no-install-recommends python3 postgresql-client socat cmake jq >/dev/null
rustup component add llvm-tools rustfmt 2>/dev/null
llvm=$(dirname "$(find "$(rustc --print sysroot)" -name llvm-cov)")
[ ! -f /out/node ] || install /out/node /usr/local/bin/node

until pg_isready -q -h agent-testdb -U agent_test -d agent_test; do sleep 1; done
nohup socat TCP-LISTEN:5432,bind=127.0.0.1,reuseaddr,fork TCP:agent-testdb:5432 >/dev/null 2>&1 &
psql postgres://agent_test@agent-testdb:5432/postgres -qXAt -v ON_ERROR_STOP=1 \
  -c "ALTER SYSTEM SET max_wal_size = '128MB'" -c "ALTER SYSTEM SET min_wal_size = '32MB'" -c "SELECT pg_reload_conf()" \
  -c "CREATE DATABASE two_bot_test_ci" -c "CREATE DATABASE two_next_backup_ci" -c "CREATE DATABASE two_next_backup_publication_ci" >/dev/null

export PAPERCLIP_RUN_SCRATCH_DIR=/tmp/scratch RUSTC_WORKSPACE_WRAPPER=/target/instrument
mkdir -p "$PAPERCLIP_RUN_SCRATCH_DIR"

case $SCOPE in
  core) packages=(-p two-bot-core -p two-bot-store -p two-bot-cutover) ;;
  bot)
    packages=(-p two-bot -p two-bot-discord -p music-worker)
    # Outside GitHub, the bot's opt-in tests accept the database only by this name.
    export TWO_GATEWAY_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test
    ;;
  *) echo "error: unknown scope $SCOPE"; exit 2 ;;
esac
# The two features a --workspace build turns on, as in CI.
packages+=(--features two-bot-core/db,two-bot-discord/db --locked)

build() {
  env -u RUSTC_WORKSPACE_WRAPPER python3 scripts/generate_command_reference.py >/dev/null
  if [ "$SCOPE" = bot ]; then
    rm -f crates/bot/tests/gateway_lifecycle_generated.rs # a stopped run leaves it, and the next line refuses to replace it
    env -u RUSTC_WORKSPACE_WRAPPER python3 tests/gateway_lifecycle/prepare.py --prepare # as CI does
  fi
  # Only this repository is measured, so dependencies build without counters.
  # The wrapper is a program because sh drops variables like CARGO_BIN_EXE_raid-list.
  cat > /tmp/instrument.rs <<'RUST'
use std::os::unix::process::CommandExt;
fn main() {
    let mut args = std::env::args_os().skip(1);
    let mut rustc = std::process::Command::new(args.next().unwrap());
    panic!("{}", rustc.args(args).args(["-C", "instrument-coverage"]).exec());
}
RUST
  rustc -o "$RUSTC_WORKSPACE_WRAPPER" /tmp/instrument.rs
  # The report reads every program here, so none may be left from another build.
  mkdir -p /target/debug && find /target/debug -maxdepth 1 -type f -delete
  nice -n 10 cargo test "${packages[@]}" --lib --bins --tests --no-run --message-format=json > /out/build.json
  jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable)
    | [(.package_id | (capture("#(?<name>[^@]+)@") // capture("/(?<name>[^/#]+)#")).name), .target.name, .executable, .manifest_path, .target.src_path] | @tsv' \
    /out/build.json | sort -u > /out/programs.tsv
}

# All programs run one after another. Side by side, two programs can build the
# same database template at once, and then one of them runs extra lines.
default_tests() {
  cargo test --no-fail-fast "${packages[@]}" --lib --bins --tests -- --test-threads=1 || echo "default tests: exit $?" >&3
}

# The opt-in tests are the database tests that CI skips. They run the programs of
# the default run. Asking cargo for fewer tests can build other programs, and the
# report would miss what those ran.
opt_in_tests() {
  local target program manifest source folder which url
  while IFS=$'\t' read -r _ target program manifest source; do
    folder=$(dirname "$manifest") which=--ignored
    # These accept only the database agent_test, in one spelling each. So all their
    # tests run here, also those that refused CI's database in the default run.
    case $target in
      game_activity_report_db | internal_events | raid_list_db | reengagement_list_db) which=--include-ignored url=postgres://agent_test:@agent-testdb:5432/agent_test ;;
      legacy_tls_fence | legacy_verify_db | staging_migrate_db) which=--include-ignored url=postgres://agent_test@agent-testdb:5432/agent_test ;;
      *) url=$TWO_TEST_DATABASE_URL ;;
    esac
    echo "     Running ${source#"$folder"/} ($program)"
    # The skipped one is a tool that rewrites the committed docs.
    (cd "$folder" && TWO_TEST_DATABASE_URL=$url "$program" "$which" --test-threads=1 --skip regenerate_reference_docs < /dev/null) ||
      echo "opt-in tests of ${folder##*/} ${source#"$folder"/}: exit $?" >&3
  done < /out/programs.tsv
}

tests() {
  local dir=/out/run-$1
  mkdir -p "$dir/profiles"
  # Eight shared profile files per program keep disk use flat.
  export LLVM_PROFILE_FILE="$dir/profiles/$2-%8m.profraw"
  "${2//-/_}_tests" 3>&1 > "$dir/tests-$2.log" 2>&1
}

# export_lines DIR: merges what both parts of one run ran into DIR/lines.lcov.
export_lines() {
  "$llvm/llvm-profdata" merge -sparse "$1"/profiles/*.profraw -o "$1/all.profdata"
  "$llvm/llvm-cov" export --format=lcov --instr-profile="$1/all.profdata" "${objects[@]}" \
    --ignore-filename-regex='(/registry/|/rustc/|/target/)' > "$1/lines.lcov"
  sed -i "s#^SF:$PWD/#SF:#" "$1/lines.lcov"
  rm -rf "$1/profiles" "$1/all.profdata"
}

report() {
  local program binary first second
  export LD_LIBRARY_PATH="$(rustc --print sysroot)/lib"
  objects=()
  while IFS=$'\t' read -r _ _ program _; do objects+=(-object "$program"); done < /out/programs.tsv
  for binary in /target/debug/*; do
    [ -f "$binary" ] && [ -x "$binary" ] && objects+=(-object "$binary")
  done
  export_lines /out/run-1 & first=$!
  export_lines /out/run-2 & second=$!
  wait "$first"
  wait "$second"
  [ "$SCOPE" != core ] || /proof/controlled.sh "$PWD" /out/programs.tsv /out/controlled
  du -sh /target
  cut -f3 /out/programs.tsv | xargs rm -f
}

"$@"
