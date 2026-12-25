#!/bin/bash
# build.sh <tree> : own target folder per machine; compiles and saves test-<name>
k=$1; n=${2:-$1}; cd ~/w3651/$k; s=$SECONDS
env -i PATH=/usr/local/cargo/bin:/usr/local/bin:/usr/bin:/bin HOME=$HOME RUSTUP_HOME=${RUSTUP_HOME:-/usr/local/rustup} CARGO_HOME=$HOME/w3651/cargo CARGO_TARGET_DIR=$HOME/w3651/target CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 cargo test --locked -p two-bot --bin two-bot --no-run --message-format=json-render-diagnostics 2>../build-$n.err >../build-$n.json; rc=$?
jq -r 'select(.executable!=null and .profile.test==true)|.executable' ../build-$n.json | tail -1 | xargs -I{} cp {} ../test-$n
echo "build $n rc=$rc $((SECONDS-s))s"; grep -E '^(error|warning: unused)' -A8 ../build-$n.err | head -40; [ $rc = 0 ] && echo "tests listed: $(cd crates/bot && ../../../test-$n --list 2>/dev/null | grep -c ': test$')"
