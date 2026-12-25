#!/bin/bash
# prep.sh base|head : fresh tree (current main, or the PR merged into it), database, and the bot test program
set -uo pipefail; . rrkit/env.sh; mkdir -p ~/kit; cp $KIT/3651/* ~/kit/
BASE=0162cca1a3afd8b82a310aa18e4dd5f06790418f; HEAD=b6351781a73507424dd61a325be3a9297d334b27; TREE=8207f0a75fd9edc77291c6f10a735fa70b88b6a9; k=$1; W=~/w3651; mkdir -p $W/ev; cd $W
export GIT_TERMINAL_PROMPT=0; g(){ git -c user.name=rv -c user.email=rv@localhost "$@"; }
( pg ) >$W/ev/pg.log 2>&1 &
[ $k = base ] && co ~/w3651/$k 3654 || co ~/w3651/$k 3651; cd ~/w3651/$k
printf '\n#[cfg(test)]\n#[path = "review_probe.rs"]\nmod review_probe;\n' >> crates/bot/src/scheduled_jobs.rs
cp ~/kit/review_probe.rs crates/bot/src/review_probe.rs; [ $k = base ] || cat ~/kit/review_probe_head2.rs >> crates/bot/src/review_probe.rs
bash ~/kit/build.sh $k; wait; cat $W/ev/pg.log
