#!/usr/bin/env bash
# Runs the Rust tests of the given packages on CI's pinned images with coverage
# on, and writes which source lines ran.
#
# usage: coverage.sh CHECKOUT OUTDIR TARGET LLVM_BIN PACKAGE...
#   TARGET is the build folder. Use the same one for both versions: they share
#   the dependencies, and each version's test programs are deleted at the end.
#   LLVM_BIN holds llvm-cov and llvm-profdata from the llvm-tools component of
#   the toolchain in rust-toolchain.toml.
#
# Writes OUTDIR/lines.lcov, OUTDIR/tests.txt (one result per test) and
# OUTDIR/run.log. The database is a throwaway container on a private network.
set -euo pipefail

checkout=$(realpath "$1") out=$(realpath -m "$2") target=$(realpath -m "$3") llvm=$(realpath "$4")
shift 4
name=exp3458-$$
rust=rust:1.100-bookworm@sha256:ade39a710ef85f3506cffcfec3e8a24ba090badef1dff2fb798f71d878833fea
postgres=postgres:18.6@sha256:5a5a84b19854a9ffaa54082c166ff4ec27473a361e496e5ea167f298f2da9722
mkdir -p "$target" "$out/profiles" "$out/scratch" "$HOME/.cargo/registry"

cleanup() {
  docker rm -f "$name-rust" "$name-pg" >/dev/null 2>&1 || true
  docker network rm "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT

# Cargo names a crate's build by its path inside the workspace, so two checkouts
# share one build folder's entries. New file times stop it from reusing the other
# version's build.
git -C "$checkout" ls-files -z crates src | (cd "$checkout" && xargs -0 touch)

docker network create "$name" >/dev/null
docker run -d --name "$name-pg" --network "$name" --network-alias agent-testdb \
  -e POSTGRES_USER=agent_test -e POSTGRES_DB=agent_test -e POSTGRES_HOST_AUTH_METHOD=trust \
  -e POSTGRES_INITDB_ARGS="-c logging_collector=on -c log_destination=jsonlog -c log_rotation_age=0 -c log_rotation_size=0" \
  --tmpfs /var/lib/postgresql:rw,size=2147483648 "$postgres" >/dev/null

packages=()
for package in "$@"; do packages+=(-p "$package"); done

docker run --name "$name-rust" --network "$name" \
  -v "$checkout:$checkout" -v "$out:/out" -v "$target:/target" -v "$llvm:/llvm:ro" \
  -v "$HOME/.cargo/registry:/usr/local/cargo/registry" -w "$checkout" \
  -e PACKAGES="${packages[*]}" -e OWNER="$(id -u):$(id -g)" \
  -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-10}" \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 \
  -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 \
  -e TWO_CUSTOM_COMMAND_TEST_CI=1 -e TWO_AUTOMATION_TRANSFER_TEST_CI=1 -e TWO_LFG_TESTDB_CI=1 \
  -e TWO_DATABASE_TLS=local-only \
  -e TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test \
  -e TWO_GATEWAY_TEST_DATABASE_URL=postgresql://agent_test@localhost:5432/agent_test \
  -e TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci \
  -e TWO_RSVP_RUNTIME_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci \
  -e TWO_BOT_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_next_backup_ci \
  "$rust" nice -n 10 bash -c '
set -euo pipefail
# Programs that a test starts with an empty environment write their profile to
# the current folder.
trap "find crates -name \"default_*.profraw\" -delete; chown -R $OWNER /out /target" EXIT
git config --global --add safe.directory "$PWD"
apt-get update -qq
apt-get install -y -qq --no-install-recommends python3 postgresql-client socat cmake jq >/dev/null
until pg_isready -q -h agent-testdb -U agent_test -d agent_test; do sleep 1; done
nohup socat TCP-LISTEN:5432,bind=127.0.0.1,reuseaddr,fork TCP:agent-testdb:5432 >/dev/null 2>&1 &
psql "postgres://agent_test@agent-testdb:5432/agent_test" -qXw -v ON_ERROR_STOP=1 \
  -c "ALTER SYSTEM SET max_wal_size = '\''128MB'\''" -c "ALTER SYSTEM SET min_wal_size = '\''32MB'\''"
psql "postgres://agent_test@agent-testdb:5432/agent_test" -qXw -c "SELECT pg_reload_conf()" >/dev/null
for db in two_bot_test_ci two_next_backup_ci two_next_backup_publication_ci; do
  createdb -h agent-testdb -U agent_test "$db"
done

export PAPERCLIP_RUN_SCRATCH_DIR=/out/scratch
python3 scripts/generate_command_reference.py >/dev/null

# Only this repository is measured, so dependencies build without counters.
# The wrapper is a program because sh drops variables like CARGO_BIN_EXE_raid-list.
cat > /tmp/instrument.rs <<"RUST"
use std::os::unix::process::CommandExt;
fn main() {
    let mut args = std::env::args_os().skip(1);
    let mut rustc = std::process::Command::new(args.next().unwrap());
    panic!("{}", rustc.args(args).args(["-C", "instrument-coverage"]).exec());
}
RUST
rustc -o /usr/local/bin/instrument /tmp/instrument.rs
export RUSTC_WORKSPACE_WRAPPER=/usr/local/bin/instrument
# Eight shared profile files per program keep disk use flat.
export LLVM_PROFILE_FILE="/out/profiles/%8m.profraw"
# The two features a --workspace build turns on, as in CI.
packages="$PACKAGES --features two-bot-core/db,two-bot-discord/db --locked"
cargo test $packages --lib --bins --tests --no-run --message-format=json > /out/build.json
jq -r "select(.reason == \"compiler-artifact\" and .profile.test and .executable) | .executable" \
  /out/build.json | sort -u > /out/programs.txt
rm -f /out/profiles/*
# Cargo frees its build lock before it runs tests, so separate groups of test
# programs run side by side. Every program still runs exactly once.
jq -r "select(.reason == \"compiler-artifact\" and .profile.test and .executable and .target.kind[0] == \"test\") | .target.name" \
  /out/build.json | sort -u > /out/test-targets.txt
run() { cargo test $packages --no-fail-fast "$@" -- --test-threads=4 > "/out/lane-$lane.log" 2>&1 || echo "lane $lane: cargo test exit $?"; }
lanes=()
lane=lib; run --lib --bins & lanes+=($!)
for lane in 0 1 2; do
  mapfile -t names < <(awk -v lane="$lane" "NR % 3 == lane { print \"--test\"; print \$1 }" /out/test-targets.txt)
  [ "${#names[@]}" -eq 0 ] || run "${names[@]}" & lanes+=($!)
done
# Name the lanes: a bare wait would also wait for socat, which never exits.
wait "${lanes[@]}"
# The opt-in database tests of the store, the only package here whose opt-in
# tests a cut removes.
case "$PACKAGES" in *two-bot-store*)
  cargo test -p two-bot-store --features two-bot-core/db,two-bot-discord/db --locked --no-fail-fast --tests \
    -- --ignored --test-threads=1 > /out/lane-ignored.log 2>&1 || echo "lane ignored: cargo test exit $?" ;;
esac
export LD_LIBRARY_PATH="$(rustc --print sysroot)/lib"
/llvm/llvm-profdata merge -sparse /out/profiles/*.profraw -o /out/all.profdata
objects=()
while read -r program; do objects+=(-object "$program"); done < /out/programs.txt
for binary in /target/debug/*; do
  [ -f "$binary" ] && [ -x "$binary" ] && objects+=(-object "$binary")
done
/llvm/llvm-cov export --format=lcov --instr-profile=/out/all.profdata "${objects[@]}" \
  --ignore-filename-regex="(/registry/|/rustc/|/target/)" > /out/lines.lcov
du -sh /target
xargs rm -f < /out/programs.txt
rm -rf /out/profiles
' 2>&1 | tee "$out/run.log" | grep -E '^(error|test result|cargo test exit|warning: unused)|panicked' || true

cat "$out"/lane-*.log | grep -E '^test .* \.\.\. (ok|FAILED|ignored)' | sort > "$out/tests.txt" || true
sed -i "s#^SF:$checkout/#SF:#" "$out/lines.lcov"
printf '%s tests, %s failed\n' "$(wc -l < "$out/tests.txt")" "$(grep -c 'FAILED$' "$out/tests.txt" || true)"
