#!/bin/bash
# go.sh PART : one independent part of the two-bot-next checks on a fresh machine
set -u; . rrkit/env.sh; k=$1; shift
case $k in
 3649-setup|3649-faults|3649-targeted|3649-suite) sudo install -d -o "$(id -un)" /home/rv; bash rrkit/3649/drive.sh setup || exit 9
   case $k in 3649-faults) bash rrkit/3649/drive.sh faults;; 3649-targeted) bash rrkit/3649/drive.sh targeted; [ "$(grep -c . /home/rv/r/out/03-runtime-compare.log)" -gt 0 ] && cat /home/rv/r/out/03-runtime-compare.log;; 3649-suite) bash rrkit/3649/drive.sh suite head; cd /home/rv/r/head/wrangler; ! grep -qE '^\s*not ok' /home/rv/r/out/05-head-suite.log;; esac;;
 3654) . rrkit/env.sh; bash rrkit/3654/run.sh setup || exit 9; for r in head parent; do bash rrkit/3654/run.sh build $r; bash rrkit/3654/run.sh suite $r; done; bash rrkit/3654/run.sh parse; bash rrkit/3654/run.sh tls;;
 3654-lint) bash rrkit/3654/run.sh setup || exit 9; bash rrkit/3654/run.sh lint; bash rrkit/3654/run.sh full head;;
 3651-head|3651-base) t=${k#3651-}; bash rrkit/3651/prep.sh $t; bash ~/kit/run.sh $t $t probes-$t 5 review_probe; [ $t = head ] && bash ~/kit/run.sh $t $t pr20 5 scheduled_jobs::sticky_tests;;
 3651-mut) bash rrkit/3651/mut.sh;;
 3651-each*) export SH=3 SI=${k#3651-each}; bash rrkit/3651/prep.sh head; [ $SI = 0 ] && { l=$(~/w3651/test-head --list 2>/dev/null | sed -n 's/: test$//p' | grep 'lease_renewals$'); bash ~/kit/run.sh head head renewals 1 --exact $l; }; bash ~/kit/each.sh head; grep -v '^0 ' ~/w3651/ev/each-head/results | while read -r c n f; do for i in 1 2 3; do cd ~/w3651/head/crates/bot; env -i PATH=/usr/local/cargo/bin:/usr/bin:/bin HOME=$HOME CARGO_MANIFEST_DIR=$PWD TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci TWO_GATEWAY_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test MEMBER_TESTDB=agent-testdb timeout 90 ~/w3651/test-head --exact "$n" --nocapture >/tmp/rr 2>&1; echo "alone $n run $i exit $?"; grep -a -A3 'panicked at' /tmp/rr | cut -c1-220 | head -4; done; done;;
 3659-merged-a) bash rrkit/3659/prep.sh merged; sed -n 1,5p rrkit/3659/m2.sh > /tmp/m; bash /tmp/m;;
 3659-merged-b) bash rrkit/3659/prep.sh merged; sed -n '1p;6,$p' rrkit/3659/m2.sh > /tmp/m; bash /tmp/m;;
 3659-base) bash rrkit/3659/prep.sh base; bash rrkit/3659/prep.sh neg; bash rrkit/3659/m1.sh;;
 3659-md) export X=d; bash rrkit/3659/prep.sh merged; sed -n 1,4p rrkit/3659/m2.sh > /tmp/m; bash /tmp/m;;
 3659-mg) export X=g; bash rrkit/3659/prep.sh merged; sed -n '1p;5p' rrkit/3659/m2.sh > /tmp/m; bash /tmp/m;;
 3659-mc) export X=g; bash rrkit/3659/prep.sh merged; sed -n '1p;10p' rrkit/3659/m2.sh > /tmp/m; bash /tmp/m;;
 3659-bd) export X=d; bash rrkit/3659/prep.sh base; bash rrkit/3659/prep.sh neg; sed -n 1,3p rrkit/3659/m1.sh > /tmp/m; bash /tmp/m;;
 3659-ng) export X=g; bash rrkit/3659/prep.sh neg; sed -n '1p;4p' rrkit/3659/m1.sh > /tmp/m; bash /tmp/m;;
 3659-lint) bash rrkit/3654/run.sh setup >/dev/null 2>&1; mkdir -p ~/w3659 ~/w3651; co ~/w3659/clean 3659; bash rrkit/3659/lint.sh; cd ~/w3659/clean; cargo fmt --all -- --check && echo fmt ok;;
esac
