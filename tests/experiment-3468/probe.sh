#!/usr/bin/env bash
# probe.sh <layout> <fail|pass>: add a made-up test of the root package, which Cargo finds by its
# place alone. Layouts: file (tests/root_probe.rs), folder (tests/probe/main.rs with a module and
# a data file), both, or data (only change that data file, so commit a passing folder first).
set -euo pipefail
[ "$2" = fail ] && answer=5 || answer=4
file() {
  cat > tests/root_probe.rs <<END
#[test]
fn root_probe() {
    assert_eq!(2 + 2, $answer, "made-up check");
}
END
}
data() { echo "$answer" > tests/probe/data/answer.txt; }
folder() {
  mkdir -p tests/probe/data
  cat > tests/probe/main.rs <<'END'
mod support;

#[test]
fn folder_probe() {
    assert_eq!(support::answer(), "4", "made-up check");
}
END
  cat > tests/probe/support.rs <<'END'
pub fn answer() -> &'static str {
    include_str!("data/answer.txt").trim()
}
END
  data
}
case $1 in
  file | folder | data) "$1" ;;
  both) file && folder ;;
  *) exit 2 ;;
esac
