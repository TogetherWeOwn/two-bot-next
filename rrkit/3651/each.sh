# each.sh <name> : every bot test in its own process, 8 at a time, 45 s limit each
n=$1; cd ~/w3651/$n/crates/bot; O=~/w3651/ev/each-$n; rm -rf $O; mkdir -p $O; s=$SECONDS
~/w3651/test-$n --list 2>/dev/null | sed -n 's/: test$//p' | grep -v 'review_probe::\|lease_renewals$' | sort | awk "NR%${SH:-1}==${SI:-0}" > $O/list
export N=$n O; one(){ f=$(echo "$1" | md5sum | cut -c1-16); env -i PATH=/usr/local/cargo/bin:/usr/bin:/bin HOME=$HOME CARGO_MANIFEST_DIR=$PWD TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci TWO_GATEWAY_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test MEMBER_TESTDB=agent-testdb timeout 45 $HOME/w3651/test-$N --exact "$1" --nocapture --include-ignored >$O/$f.txt 2>&1; echo "$? $1 $f"; }; export -f one
tr '\n' '\0' < $O/list | xargs -0 -P 8 -I{} bash -c 'one "$1"' _ {} > $O/results
echo "$n tests $(wc -l < $O/list) pass $(grep -c '^0 ' $O/results) fail $(grep -vc '^0 \|^124 ' $O/results) timeout $(grep -c '^124 ' $O/results) $((SECONDS-s))s"; grep -v '^0 ' $O/results | sort
