#!/bin/bash
# prep.sh base|merged|neg
set -uo pipefail; . rrkit/env.sh; mkdir -p ~/k3659; ln -sfn $KIT/3659 ~/k3659/kit; pg; k=$1; W=~/w3659; mkdir -p $W/bin $W/out; cd $W; export GIT_TERMINAL_PROMPT=0
BASE=0162cca1a3afd8b82a310aa18e4dd5f06790418f; HEAD=b69d54a66fdfb241c2cd703230efafa2dd1e61ad; TREE=64d69507207020724caf81fca39787108600490d; g(){ git -c user.name=rv -c user.email=rv@localhost "$@"; }
co ~/w3659/$k 3659; cd ~/w3659/$k; BASE=$(S 3651 2)
[ $k = merged ] && g clone -q . ../clean
if [ $k = base ]; then g checkout -q $BASE -- crates/core/src crates/discord/src docs; echo "base: main's sources, the PR's tests. product files that differ from main: $(git diff --name-only $BASE -- crates/*/src | grep -v _tests | wc -l)"; fi
if [ $k = neg ]; then sed -i 's/^const WAITING_LOOKUPS: usize = 32;/const WAITING_LOOKUPS: usize = 4096;/; s/^const WAITING_LOOKUPS_PER_MEMBER: usize = 8;/const WAITING_LOOKUPS_PER_MEMBER: usize = 4096;/' crates/discord/src/custom_commands.rs; git diff --stat; fi
git apply --3way ~/k3659/kit/scenarios.patch 2>&1 | grep -v 'cleanly' ; cat ~/k3659/kit/probes.rs >> crates/discord/tests/custom_command_runtime.rs
export PATH=/usr/local/cargo/bin:$PATH CARGO_TARGET_DIR=~/w3651/target CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
for x in ${X:-d g}; do s=$SECONDS; l=$W/out/build-$k-$x.log
 if [ $x = d ]; then a="--features db -p two-bot-discord --test custom_command_runtime"; else a="--features two-bot-core/db -p two-bot --bin two-bot"; fi
 cargo test --locked $a --no-run >$l 2>&1; rc=$?; grep -q "/w3659/$k/crates" $l || rc="$rc STALE"
 [ "$rc" = 0 ] && cp "$(grep -oE 'Executable .*\((.*)\)' $l | tail -1 | sed 's/.*(//;s/)//')" $W/bin/$k-$x || { grep -E '^error' -A9 $l | head -40; tail -5 $l; }
 echo "$k $x build=$rc $((SECONDS-s))s"; done
