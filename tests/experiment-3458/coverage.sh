#!/usr/bin/env bash
# Runs Rust tests on CI's pinned images with coverage on, and writes which source
# lines ran. Needs Docker.
#
# usage: coverage.sh CHECKOUT OUTDIR TARGET [SCOPE]
#   SCOPE is "core" for the tests of core, store and cutover (the default), or
#   "bot" for the tests of the bot, discord and music-worker.
#   TARGET is the build folder. Use the same one for both versions: they share
#   the dependencies, and each version's test programs are deleted at the end.
#
# Everything runs twice, so the difference between OUTDIR/run-1 and OUTDIR/run-2
# is what still varies by itself. Each holds lines.lcov and the tests-*.log files
# of its default and its opt-in tests. Those four parts run side by side, each in
# its own container with its own empty database server. Inside a part, the test
# programs run one after another, one test at a time, and draw their random input
# from one fixed seed. For core, controlled.sh adds OUTDIR/controlled. The
# commands inside the containers are in in_container.sh.
set -euo pipefail

checkout=$(realpath "$1") out=$(realpath -m "$2") target=$(realpath -m "$3") scope=${4:-core}
proof=$(realpath "$(dirname "$0")")
name=exp3458-$$
rust=rust:1.100-bookworm@sha256:ade39a710ef85f3506cffcfec3e8a24ba090badef1dff2fb798f71d878833fea
postgres=postgres:18.6@sha256:5a5a84b19854a9ffaa54082c166ff4ec27473a361e496e5ea167f298f2da9722
node=node:22-bookworm-slim@sha256:c88745c2d38bc82ba20d2bdfdb18423b1d2b8968dbcfc6dbae140044ed14b31e
mkdir -p "$target" "$out/controlled" "$HOME/.cargo/registry"

cleanup() {
  docker ps -aq --filter "label=$name" | xargs -r docker rm -f >/dev/null 2>&1 || true
  docker network ls -q --filter "label=$name" | xargs -r docker network rm >/dev/null 2>&1 || true
  rm -f "$checkout/crates/bot/tests/gateway_lifecycle_generated.rs" "$out/node"
}
trap cleanup EXIT

# Cargo names a crate's build by its path inside the workspace, so two checkouts
# share one build folder's entries. New file times stop it from reusing the other
# version's build.
git -C "$checkout" ls-files -z crates src | (cd "$checkout" && xargs -0 touch)

# One test of music-worker plays a track through the music Worker under Node.
if [ "$scope" = bot ]; then
  docker run --rm --label "$name" -u "$(id -u):$(id -g)" -e HOME=/tmp -v "$checkout:$checkout" -v "$out:/out" -w "$checkout" "$node" \
    sh -c 'npm ci --prefix wrangler --omit=dev --ignore-scripts --no-audit --no-fund >/dev/null && cp /usr/local/bin/node /out/node'
fi

# step NAME STEP...: one step of in_container.sh, next to a new database server.
step() {
  local id=$name-$1 log=$out/$1.log
  shift
  docker network create --label "$name" "$id" >/dev/null
  docker run -d --label "$name" --name "$id-pg" --network "$id" --network-alias agent-testdb \
    -e POSTGRES_USER=agent_test -e POSTGRES_DB=agent_test -e POSTGRES_HOST_AUTH_METHOD=trust \
    -e POSTGRES_INITDB_ARGS="-c logging_collector=on -c log_destination=jsonlog -c log_rotation_age=0 -c log_rotation_size=0" \
    --tmpfs /var/lib/postgresql:rw,size=2147483648 "$postgres" >/dev/null
  docker run --label "$name" --name "$id-rust" --network "$id" \
    -v "$checkout:$checkout" -v "$out:/out" -v "$target:/target" -v "$proof:/proof:ro" \
    -v "$HOME/.cargo/registry:/usr/local/cargo/registry" -w "$checkout" \
    -e OWNER="$(id -u):$(id -g)" -e SCOPE="$scope" \
    -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-10}" -e PROPTEST_RNG_SEED="${PROPTEST_RNG_SEED:-3458}" \
    -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 \
    -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 \
    -e TWO_CUSTOM_COMMAND_TEST_CI=1 -e TWO_AUTOMATION_TRANSFER_TEST_CI=1 -e TWO_LFG_TESTDB_CI=1 -e MEMBER_TESTDB=agent-testdb \
    -e TWO_DATABASE_TLS=local-only \
    -e TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test \
    -e TWO_GATEWAY_TEST_DATABASE_URL=postgresql://agent_test@localhost:5432/agent_test \
    -e TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci \
    -e TWO_RSVP_RUNTIME_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci \
    -e TWO_BOT_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_next_backup_ci \
    "$rust" /proof/in_container.sh "$@" 2>&1 | tee "$log" | { grep -E '^(error|default tests|opt-in tests)|panicked' || true; }
  docker rm -f "$id-rust" "$id-pg" >/dev/null
}

step build build
parts=()
for run in 1 2; do
  for tests in default opt-in; do
    step "run-$run-$tests" tests "$run" "$tests" &
    parts+=($!)
  done
done
for part in "${parts[@]}"; do wait "$part"; done
step report report
