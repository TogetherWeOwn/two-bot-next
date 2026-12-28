#!/usr/bin/env python3
"""Write what production applied and lacks, for checks/live-base of mausbot-tools.

usage: live_ledger.py PLAN FOLDER
PLAN is the manifest of `staging-migrate --target production --plan`. The ledgers go to FOLDER/cutover.json and
FOLDER/store.json: the applied files with their SHA-384, and the pending ones, in the order of the deploy.
"""

import json
from pathlib import Path
import sys

from script_intake import decode_json

ROOT = Path(__file__).resolve().parents[1]
CHAINS = {
    "cutover": ("ledger_before", "pending_before"),
    "store": ("ledger_store_before", "pending_store_before"),
}


def ledger(plan, chain, root=ROOT):
    files = {}
    for path in (root / "crates" / chain / "migrations").glob("*.sql"):
        version = int(path.name.split("_")[0])
        if version in files:
            raise ValueError(f"{path.name} has the version of {files[version]}")
        files[version] = path.name
    applied, pending = (plan[key] for key in CHAINS[chain])
    if not all(row["success"] is True for row in applied):
        raise ValueError(f"the {chain} ledger has a failed migration")
    return {
        "runner": "sqlx",
        "applied": [[files[row["version"]], row["sha384"]] for row in applied],
        "pending": [files[version] for version in pending],
    }


def main(plan_path, folder):
    plan = decode_json(Path(plan_path).read_text(encoding="utf-8"))
    if plan["mode"] != "plan" or plan["migration_target"] != "production":
        sys.exit("::error::this is not a plan for production")
    for chain in CHAINS:
        (Path(folder) / f"{chain}.json").write_text(json.dumps(ledger(plan, chain)), encoding="utf-8")


if __name__ == "__main__":
    main(*sys.argv[1:])
