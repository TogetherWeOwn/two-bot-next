#!/usr/bin/env bash
# Use a clean throwaway checkout with PostgreSQL 18 and an unprivileged user.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
example=crates/cutover/examples/presence_cost.rs
mkdir -p crates/cutover/examples
test ! -e "$example"
cp tests/experiment-3464/presence_cost.rs "$example"
trap 'rm -f "$example"' EXIT
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
cargo build --locked --release -p two-bot-cutover --example presence_cost
cd tests/experiment-3464
python3 -B - <<'PY'
import os
import subprocess
import tempfile
from pathlib import Path
from replay import Database, PG, ROOT

with tempfile.TemporaryDirectory() as work:
    root = Path(work)
    db = Database(root)
    db.start(root / "pg")
    try:
        db.template(ROOT)
        subprocess.run([Path(os.environ["CARGO_TARGET_DIR"]) / "release/examples/presence_cost", root], check=True)
    finally:
        subprocess.run([PG / "pg_ctl", "-D", root / "pg", "-m", "immediate", "stop"], check=True)
PY
