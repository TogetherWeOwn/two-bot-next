# t.sh log tree d|g args
export TWO_CUSTOM_COMMAND_TEST_CI=1 TWO_AUTOMATION_TRANSFER_TEST_CI=1 CI=true TWO_DATABASE_TLS=local-only MEMBER_TESTDB=agent-testdb
export TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci TWO_GATEWAY_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test
l=~/w3659/out/$1.log; t=$2; k=$3; shift 3; [ $k = d ] && cd ~/w3659/$t/crates/discord || cd ~/w3659/$t/crates/bot
timeout 240 ~/w3659/bin/$t-$k "$@" >$l 2>&1; echo "exit=$?" >>$l
echo "## $(basename $l .log) | $(grep -aoE '^test result.{0,70}' $l | tail -1) | $(tail -1 $l)"; grep -aoE '(RV|VERIFY|REPORT) .*' $l | cut -c1-420; grep -aE '^test .*FAILED$|left:|right:|panicked' $l | grep -v 'command_backlog.rs:212' | cut -c1-260 | head -${H:-14}
