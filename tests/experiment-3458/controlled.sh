#!/usr/bin/env bash
# Repeats the two places where coverage changed from run to run, under
# conditions that this script fixes. coverage.sh runs it in its container, once
# per version, after it built the test programs.
#
# usage: controlled.sh CHECKOUT PROGRAMS OUTDIR
#   PROGRAMS lists the test programs as "package<TAB>target<TAB>path".
#
# Writes to OUTDIR:
#   permission-log.txt   what the bot logs when it refuses each restricted command
#   permission-order.tsv how often the two log lines ran, for each test order
#   naming-seeds.tsv     how often the ten naming lines ran, for each random seed
set -euo pipefail

core=$1/crates/core programs=$2 out=$3
llvm=$(dirname "$(find "$(rustc --print sysroot)" -name llvm-cov)")
LD_LIBRARY_PATH=$(rustc --print sysroot)/lib
work=$(mktemp -d)
# Programs that are only built or listed leave their profile here too.
LLVM_PROFILE_FILE=$work/other-%p.profraw
export core llvm work LD_LIBRARY_PATH LLVM_PROFILE_FILE
example=$core/examples/experiment_3458_permission_log.rs
trap 'rm -rf "$work" "$example"' EXIT

program() { awk -F'\t' -v name="$1" '$1 == "two-bot-core" && $2 == name { print $3 }' "$programs"; }

# hits NAME SOURCE LINES PROGRAM ARGS...: runs one test program with a profile of
# its own and prints how often each line ran. Every step returns its own failure,
# because "set -e" does not reach into $(hits ...).
hits() {
  local name=$1 source=$2 lines=$3 test=$4
  shift 4
  (cd "$core" && LLVM_PROFILE_FILE="$work/$name-%p.profraw" "$test" "$@" > "$work/$name.log" 2>&1) || { cat "$work/$name.log" >&2; return 1; }
  "$llvm/llvm-profdata" merge -sparse "$work/$name"-*.profraw -o "$work/$name.profdata" || return 1
  "$llvm/llvm-cov" export --format=lcov --instr-profile="$work/$name.profdata" "$test" --sources "$core/src/$source" |
    awk -F'[:,]' -v lines="$lines" '/^DA:/ { hits[$2] = $3 }
      END { n = split(lines, want, " ")
        for (i = 1; i <= n; i++) if (!(want[i] in hits)) { print "no count for line " want[i] > "/dev/stderr"; exit 1 }
        for (i = 1; i <= n; i++) printf "%s%s", hits[want[i]], i < n ? "\t" : "\n" }' || return 1
  rm -f "$work/$name"-*.profraw "$work/$name.profdata"
}
export -f hits

# router.rs: 794 permission checks, 800 refusals, 804 and 806 format the log line.
log_lines="794 800 804 806"

# 1. A listener is on during every refusal, so the bot must format and log each one.
cp "$(dirname "$0")/permission_log.rs" "$example"
probe=$(cd "$core" && cargo build -p two-bot-core --features two-bot-core/db --locked --example experiment_3458_permission_log \
  --message-format=json | jq -r 'select(.executable and .target.name == "experiment_3458_permission_log") | .executable')
logged=$(hits probe router.rs "$log_lines" "$probe")
{
  printf 'schedule\truns\tchecks\trefusals\tline 804\tline 806\n'
  printf 'listener on during every refusal\t1\t%s\n' "$logged"
} > "$out/permission-order.tsv"
grep command_permission_denied "$work/probe.log" | sed 's/^ *//' > "$out/permission-log.txt"

# 2. The two existing tests that met in the old coverage runs: one installs a
# log listener, the other refuses 2,400 commands. First one after the other, in
# both orders, then side by side.
it=$(program it)
listener=$("$it" --list | sed -n 's/^\(.*database_url_acceptance::unsupported_queries.*\): test$/\1/p')
refuser=$("$it" --list | sed -n 's/^\(.*routing_order_and_denials_match_the_frozen_contract.*\): test$/\1/p')
[[ $listener && $refuser ]] || { echo "the two router tests were not found" >&2; exit 1; }
for seed in 1 2 3 4 5 6 7 8 9 10 11 12; do
  # Test order can only be chosen through an unstable test runner flag.
  row=$(RUSTC_BOOTSTRAP=1 hits order router.rs "$log_lines" "$it" --exact "$listener" "$refuser" --test-threads=1 \
    -Z unstable-options --shuffle-seed "$seed")
  first=$(grep -m1 -E '^test .* ok$' "$work/order.log")
  case "$first" in *database_url*) order="listener, then refusals" ;; *) order="refusals, then listener" ;; esac
  printf '%s\t%s\n' "$order" "$row"
done | sort | uniq -c | sed -E 's/^ *([0-9]+) ([^\t]*)/\2\t\1/' >> "$out/permission-order.tsv"
for run in $(seq 40); do
  hits side router.rs "$log_lines" "$it" --exact "$listener" "$refuser" --test-threads=2
done | awk -F'\t' '
  { checks = $1; refusals = $2; for (c = 3; c <= 4; c++) { if (NR == 1 || $c < low[c]) low[c] = $c; if ($c > high[c]) high[c] = $c } }
  END { printf "side by side\t%d\t%s\t%s\t%s to %s\t%s to %s\n", NR, checks, refusals, low[3], high[3], low[4], high[4] }' >> "$out/permission-order.tsv"

# 3. The random template test, once per seed.
naming_lines="783 868 869 873 874 875 876 877 879 894"
naming=$(program voice_conditions)
export naming naming_lines
{
  printf 'seed\t%s\n' "$(tr ' ' '\t' <<<"$naming_lines")"
  seq 128 | xargs -P 8 -I{} bash -c 'row=$(PROPTEST_RNG_SEED={} hits "seed{}" voice_naming.rs "$naming_lines" "$naming" --exact property_condition_nodes_never_panic) && printf "%s\t%s\n" {} "$row"' | sort -n
} > "$out/naming-seeds.tsv"
