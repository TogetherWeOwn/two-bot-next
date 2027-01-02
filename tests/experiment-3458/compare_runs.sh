#!/usr/bin/env bash
# Compares coverage.sh runs: each version with itself, each run before the cuts
# with each run after them, and both runs before with both runs after.
#
# usage: compare_runs.sh HEAD_CHECKOUT BEFORE_OUTDIR AFTER_OUTDIR EVIDENCE_DIR
#
# Writes to EVIDENCE_DIR:
#   runs.tsv               test results and source lines that ran, for each run
#   tests-totals.txt       results per outcome, for each pair
#   tests-changed.tsv      every result that differs, for each pair
#   tests-failing.tsv      failed tests of each run with the start of the message
#   tests-self-skipped.tsv tests of each run that pass without testing anything
#   coverage-per-crate.tsv surviving lines that ran, were lost or gained
#   coverage-changed.tsv   every line that was lost or gained, for each pair
# With both runs taken together, a line ran when it ran in either of them.
set -euo pipefail

checkout=$1 before=$2 after=$3 out=$4
proof=$(dirname "$0")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$out"

# lines NAME OLD_COMMIT NEW_COMMIT OLD_LCOV NEW_LCOV
lines() {
  # Exit code 1 means that a line was lost, which the report must show.
  "$proof/compare_coverage.py" "$checkout" "$2" "$3" "$4" "$5" > "$work/$1.lines" 2> "$work/$1.crates" || [ $? = 1 ]
}
tests() { "$proof/compare_tests.py" "$2" "$3" > "$work/$1.tests" 2> "$work/$1.totals"; }

pairs=("before 1, before 2" "after 1, after 2" "before 1, after 1" "before 1, after 2" "before 2, after 1" "before 2, after 2")
jobs=()
for pair in "${pairs[@]}"; do
  [[ $pair =~ ^(before|after)\ (.),\ (before|after)\ (.)$ ]]
  old=${!BASH_REMATCH[1]}/run-${BASH_REMATCH[2]} new=${!BASH_REMATCH[3]}/run-${BASH_REMATCH[4]}
  from=HEAD~1 to=HEAD~1
  [ "${BASH_REMATCH[1]}" = before ] || from=HEAD
  [ "${BASH_REMATCH[3]}" = before ] || to=HEAD
  tests "$pair" "$old" "$new" & jobs+=($!)
  lines "$pair" "$from" "$to" "$old/lines.lcov" "$new/lines.lcov" & jobs+=($!)
done
together="before 1 and 2, after 1 and 2"
lines "$together" HEAD~1 HEAD "$before/run-1/lines.lcov,$before/run-2/lines.lcov" "$after/run-1/lines.lcov,$after/run-2/lines.lcov" & jobs+=($!)
for version in before after; do
  for run in 1 2; do
    file=${!version}/run-$run/lines.lcov
    lines "$version $run" HEAD HEAD "$file" "$file" & jobs+=($!)
  done
done
for job in "${jobs[@]}"; do wait "$job"; done

{
  printf 'version\trun\ttests\tprograms\tpassed\tfailed\tignored\tsource lines that ran\n'
  for version in before after; do
    for run in 1 2; do
      for tests in default opt-in; do
        awk -v key="$version\t$run\t$tests" -v lines="$(awk '$1 == "all" { print $2 }' "$work/$version $run.crates")" '
          /^test result:/ { n++; ok += $4; bad += $6; skip += $8 }
          END { printf "%s\t%d\t%d\t%d\t%d\t%d\n", key, n, ok, bad, skip, lines }' "${!version}/run-$run/tests-$tests.log"
      done
    done
  done
} > "$out/runs.tsv"

# grouped HEADER: turns "where<TAB>difference" rows into one row per difference,
# with every place it was seen in.
grouped() {
  printf '%s\n' "$1"
  awk '{ where = $0; sub(/\t.*/, "", where); sub(/^[^\t]*\t/, "")
      if (!($0 in seen)) order[++n] = $0
      seen[$0] = seen[$0] (seen[$0] ? "; " : "") where }
    END { for (i = 1; i <= n; i++) printf "%s\t%s\n", order[i], seen[order[i]] }'
}

for version in before after; do
  for run in 1 2; do
    cat "${!version}/run-$run"/tests-*.log | awk -v key="$version $run" '
      /^thread .* panicked at / { split($0, part, "\047"); test = part[2]; getline message
        if (!(test in first)) { gsub(/\/[^ "]*\/(crates|out)\//, "", message); first[test] = substr(message, 1, 160) } }
      /^---- .* stdout ----$/ { test = $2 }
      /^Error: / && !(test in first) { first[test] = substr($0, 1, 160) }
      /^failures:$/ { list = 1 }
      /^test result:/ { list = 0 }
      list && /^    [^ ]+$/ { failed[$1] }
      END { for (test in failed) printf "%s\t%s\t%s\n", key, test, first[test] }' | sort
  done
done | grouped $'test\tfirst line of its message\truns' > "$out/tests-failing.tsv"

for version in before after; do
  commit=HEAD~1
  [ "$version" = before ] || commit=HEAD
  for run in 1 2; do
    "$proof/self_skips.py" "$checkout" "$commit" "${!version}/run-$run/lines.lcov" | cut -f1,3 | sed "s/^/$version $run\t/"
  done
done | grouped $'line\tmessage\truns' > "$out/tests-self-skipped.tsv"

for pair in "${pairs[@]}"; do sed 1d "$work/$pair.tests" | sed "s/^/$pair\t/"; done |
  grouped $'change\trun\tprogram\ttest\toutcome\tresults\tcompared' > "$out/tests-changed.tsv"
for pair in "${pairs[@]}" "$together"; do cut -f1,2 "$work/$pair.lines" | sed "s/^/$pair\t/"; done |
  grouped $'change\tline\tcompared' > "$out/coverage-changed.tsv"
for pair in "${pairs[@]}"; do
  echo "$pair"
  cat "$work/$pair.totals"
  echo
done > "$out/tests-totals.txt"
{
  printf 'compared\tcrate\tsurviving lines that ran before\tlost\tgained\tdeleted\n'
  for pair in "${pairs[@]}" "$together"; do sed '1d;$d' "$work/$pair.crates" | sed "s/^/$pair\t/"; done
} > "$out/coverage-per-crate.tsv"
for pair in "${pairs[@]}" "$together"; do echo "$pair: $(tail -n 1 "$work/$pair.crates")"; done
