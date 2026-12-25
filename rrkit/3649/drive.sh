#!/bin/bash
# Current main against the PR head merged into it. Usage: drive.sh setup|quick|suite
set -u; . rrkit/env.sh
export REVIEW_TMP_ROOT=/home/rv/tmp; R=/home/rv/r; S=$KIT/3649; O=$R/out; mkdir -p "$O"
HEAD=6c8e21c08472c8200de8d7c882a0f93b4edbb4b4; BASE=0162cca1a3afd8b82a310aa18e4dd5f06790418f; TREE=6d1a9361ec556d44642fca9906862917d6949995
C="env -i PATH=/usr/local/bin:/usr/bin:/bin HOME=/home/rv GIT_TERMINAL_PROMPT=0 git -c user.name=rv -c user.email=rv@localhost"
. "$S/common.sh"; ensure_node22; set +e; export SCRUB_PATH REVIEW_HOME REVIEW_TMP REVIEW_NPM_CACHE
step(){ local n=$1 d=$2; shift 2; run_scrubbed "$d" "$O/$n.log" "$@"; set +e; echo "$n rc=$LAST_RC wall=${LAST_WALL_S}s"; }
copy(){ mkdir -p "$2/wrangler"; tar -C "$R/$1/wrangler" --exclude=./node_modules -cf - . | tar -C "$2/wrangler" -xf -; cp -al "$R/$1/wrangler/node_modules" "$2/wrangler/node_modules"; for x in "$R/$1"/*; do b=$(basename "$x"); [ $b = wrangler ] || ln -s "$x" "$2/$b"; done; }
case $1 in
setup)
  co $R/base main; co $R/head 3649
  ( cd $R/base/wrangler; step 01-base-ci $R/base/wrangler npm ci ) & step 01-head-ci $R/head/wrangler npm ci; wait
  for t in base head; do step 01-$t-audit $R/$t/wrangler npm audit --audit-level=high --include=dev; step 01-$t-bindings $R/$t/wrangler python3 scripts/check-env-bindings.py wrangler.toml; step 01-$t-lint $R/$t/wrangler npm run lint; step 01-$t-typecheck $R/$t/wrangler npm run typecheck; done;;
faults) for d in src staging scripts test; do SHARD=$d python3 -u "$S/plant_fault.py" $R/head $R/base "$O"; done
  for t in head base; do echo "$t dirty after faults: $($C -C "$R/$t" status --porcelain | wc -l)"; done;;
targeted)
  T="node --import ./test/cloudflare-loader.mjs --test --test-reporter=tap"; A=test/music-scrobbler.test.ts; B=test/music-waituntil.test.ts; rm -rf $R/t
  copy base $R/t/newbase; for f in $A $B; do cp $R/head/wrangler/$f $R/t/newbase/wrangler/$f; done
  copy head $R/t/noscrob; cp $R/base/wrangler/src/music/scrobbler.ts $R/t/noscrob/wrangler/src/music/
  copy head $R/t/nointer; cp $R/base/wrangler/src/music/interactions.ts $R/t/nointer/wrangler/src/music/
  step 04-head-changed $R/head/wrangler $T $A $B test/music-b3-probe.test.ts &
  ( step 04-new-on-base-scrobbler $R/t/newbase/wrangler $T $A; step 04-new-on-base-waituntil $R/t/newbase/wrangler $T $B ) &
  ( step 04-head-no-scrobbler-fix $R/t/noscrob/wrangler $T $A; step 04-head-no-interactions-fix $R/t/nointer/wrangler $T $B ) & wait
  for f in $O/04-*.log; do echo "$(basename $f) $(grep -E '^# (tests|pass|fail) ' $f | tr '\n' ' ')"; grep -E '^\s*not ok' $f | sed 's/^/   /' | head -6; done
  bash $S/03-runtime-compare.sh $R/head $R/base $O; echo "03-runtime-compare rc=$?";;
suite) t=$2; step 05-$t-suite $R/$t/wrangler npm test -- --test-reporter=tap; grep -E '^# (tests|pass|fail|skipped) ' $O/05-$t-suite.log | tr '\n' ' '; echo; grep -E '^\s*not ok' $O/05-$t-suite.log | head;;
esac
