#!/usr/bin/env bash
# The part of coverage.sh that runs inside the Rust container, in the checkout.
set -euo pipefail

# Programs that a test starts with an empty environment write their profile to
# the current folder.
trap 'find crates -name "default_*.profraw" -delete; chown -R "$OWNER" /out /target docs/generated' EXIT
git config --global --add safe.directory "$PWD"
apt-get update -qq
apt-get install -y -qq --no-install-recommends python3 postgresql-client socat cmake jq >/dev/null
rustup component add llvm-tools 2>/dev/null

admin() { psql postgres://agent_test@agent-testdb:5432/postgres -qXAtw -v ON_ERROR_STOP=1 "$@"; }
until pg_isready -q -h agent-testdb -U agent_test -d agent_test; do sleep 1; done
nohup socat TCP-LISTEN:5432,bind=127.0.0.1,reuseaddr,fork TCP:agent-testdb:5432 >/dev/null 2>&1 &
admin -c "ALTER SYSTEM SET max_wal_size = '128MB'" -c "ALTER SYSTEM SET min_wal_size = '32MB'" -c "SELECT pg_reload_conf()" >/dev/null

# Tests leave template databases and roles behind, and a later run takes a
# shorter path when it finds them.
empty_server() {
  admin <<'SQL'
SELECT format('ALTER DATABASE %I IS_TEMPLATE false', datname) FROM pg_database
  WHERE datname NOT IN ('postgres', 'template0', 'template1') \gexec
SELECT format('DROP DATABASE %I WITH (FORCE)', datname) FROM pg_database
  WHERE datname NOT IN ('postgres', 'template0', 'template1') \gexec
SELECT format('DROP ROLE %I', rolname) FROM pg_roles
  WHERE rolname !~ '^pg_' AND rolname <> 'agent_test' \gexec
CREATE DATABASE agent_test;
CREATE DATABASE two_bot_test_ci;
CREATE DATABASE two_next_backup_ci;
CREATE DATABASE two_next_backup_publication_ci;
SQL
}

export PAPERCLIP_RUN_SCRATCH_DIR=/out/scratch
python3 scripts/generate_command_reference.py >/dev/null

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
rustc -o /usr/local/bin/instrument /tmp/instrument.rs
export RUSTC_WORKSPACE_WRAPPER=/usr/local/bin/instrument

# The two features a --workspace build turns on, as in CI.
features=(--features two-bot-core/db,two-bot-discord/db --locked)
packages=(-p two-bot-core -p two-bot-store -p two-bot-cutover "${features[@]}")
cargo test "${packages[@]}" --lib --bins --tests --no-run --message-format=json > /out/build.json
jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable)
  | [(.package_id | capture("#(?<name>[^@]+)@").name), .target.name, .executable, .target.kind[0]] | @tsv' \
  /out/build.json | sort -u > /out/programs.tsv
awk -F'\t' '$4 == "test" { print $2 }' /out/programs.tsv | sort -u > /out/test-targets.txt
llvm=$(dirname "$(find "$(rustc --print sysroot)" -name llvm-cov)")
objects=()
while IFS=$'\t' read -r _ _ program _; do objects+=(-object "$program"); done < /out/programs.tsv
for binary in /target/debug/*; do
  [ -f "$binary" ] && [ -x "$binary" ] && objects+=(-object "$binary")
done

# Cargo frees its build lock before it runs tests, so separate groups of test
# programs run side by side. Every program still runs exactly once.
lane() {
  local lane=$1
  shift
  cargo test --no-fail-fast "$@" > "$dir/lane-$lane.log" 2>&1 || echo "lane $lane: cargo test exit $?"
}
for dir in /out/run-1 /out/run-2; do
  mkdir -p "$dir/profiles"
  empty_server
  # Eight shared profile files per program keep disk use flat.
  export LLVM_PROFILE_FILE="$dir/profiles/%8m.profraw"
  lanes=()
  lane lib "${packages[@]}" --lib --bins -- --test-threads=1 & lanes+=($!)
  for number in 0 1 2; do
    mapfile -t names < <(awk -v lane="$number" 'NR % 3 == lane { print "--test"; print $1 }' /out/test-targets.txt)
    lane "$number" "${packages[@]}" "${names[@]}" -- --test-threads=1 & lanes+=($!)
  done
  # Name the lanes: a bare wait would also wait for socat, which never exits.
  wait "${lanes[@]}"
  # The opt-in database tests of the store, the only package here whose opt-in
  # tests a cut removes.
  lane ignored -p two-bot-store "${features[@]}" --tests -- --ignored --test-threads=1
  (
    export LD_LIBRARY_PATH="$(rustc --print sysroot)/lib"
    "$llvm/llvm-profdata" merge -sparse "$dir"/profiles/*.profraw -o "$dir/all.profdata"
    "$llvm/llvm-cov" export --format=lcov --instr-profile="$dir/all.profdata" "${objects[@]}" \
      --ignore-filename-regex='(/registry/|/rustc/|/target/)' > "$dir/lines.lcov"
  )
  sed -i "s#^SF:$PWD/#SF:#" "$dir/lines.lcov"
  rm -rf "$dir/profiles" "$dir/all.profdata"
done
unset LLVM_PROFILE_FILE

/proof/controlled.sh "$PWD" /out/programs.tsv /out/controlled
du -sh /target
cut -f3 /out/programs.tsv | xargs rm -f
