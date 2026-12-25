#!/bin/bash
# run.sh <test-binary-name> <tree> <label> <threads> <filters...>
n=$1 d=$2 l=$3 th=$4; shift 4; cd ~/w3651/$d/crates/bot
env -i PATH=/usr/local/cargo/bin:/usr/local/bin:/usr/bin:/bin HOME=$HOME CARGO_MANIFEST_DIR=$PWD TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci MEMBER_TESTDB=agent-testdb TWO_GATEWAY_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test timeout 300 ~/w3651/test-$n "$@" --test-threads=$th --nocapture > ~/w3651/ev/$l.txt 2>&1
echo "$l exit=$? $(grep '^test result' ~/w3651/ev/$l.txt)"; grep -aE '^test .*FAILED$|^    [a-z_]+::' ~/w3651/ev/$l.txt | sort -u | head -20
