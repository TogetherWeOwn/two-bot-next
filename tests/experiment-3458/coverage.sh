#!/usr/bin/env bash
# Runs the Rust tests of core, store and cutover on CI's pinned images with
# coverage on, and writes which source lines ran. Needs Docker.
#
# usage: coverage.sh CHECKOUT OUTDIR TARGET
#   TARGET is the build folder. Use the same one for both versions: they share
#   the dependencies, and each version's test programs are deleted at the end.
#
# The test programs run one after another, one test at a time, and draw their random
# input from one fixed seed. Everything runs twice, so the difference between OUTDIR/run-1 and
# OUTDIR/run-2 is what still varies by itself. Each holds lines.lcov and the
# tests-*.log files of its tests. controlled.sh adds OUTDIR/controlled. The
# database is a throwaway container on a private network. The commands inside the
# Rust container are in in_container.sh.
set -euo pipefail

checkout=$(realpath "$1") out=$(realpath -m "$2") target=$(realpath -m "$3")
proof=$(realpath "$(dirname "$0")")
name=exp3458-$$
rust=rust:1.100-bookworm@sha256:ade39a710ef85f3506cffcfec3e8a24ba090badef1dff2fb798f71d878833fea
postgres=postgres:18.6@sha256:5a5a84b19854a9ffaa54082c166ff4ec27473a361e496e5ea167f298f2da9722
mkdir -p "$target" "$out/controlled" "$out/scratch" "$HOME/.cargo/registry"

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

docker run --name "$name-rust" --network "$name" \
  -v "$checkout:$checkout" -v "$out:/out" -v "$target:/target" -v "$proof:/proof:ro" \
  -v "$HOME/.cargo/registry:/usr/local/cargo/registry" -w "$checkout" \
  -e OWNER="$(id -u):$(id -g)" \
  -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-10}" -e PROPTEST_RNG_SEED="${PROPTEST_RNG_SEED:-3458}" \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 \
  -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 \
  -e TWO_CUSTOM_COMMAND_TEST_CI=1 -e TWO_AUTOMATION_TRANSFER_TEST_CI=1 -e TWO_LFG_TESTDB_CI=1 \
  -e TWO_DATABASE_TLS=local-only \
  -e TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test \
  -e TWO_GATEWAY_TEST_DATABASE_URL=postgresql://agent_test@localhost:5432/agent_test \
  -e TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci \
  -e TWO_RSVP_RUNTIME_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci \
  -e TWO_BOT_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_next_backup_ci \
  "$rust" nice -n 10 /proof/in_container.sh 2>&1 | tee "$out/run.log" | { grep -E '^(error|tests )|panicked' || true; }
