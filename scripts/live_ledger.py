#!/usr/bin/env python3
"""Write what production applied and lacks, for checks/live-base of mausbot-tools.

usage: live_ledger.py PLAN FOLDER
PLAN is the manifest of `staging-migrate --target production --plan`. The ledgers go to FOLDER/cutover.json and
FOLDER/store.json: the applied files with their SHA-384, and the pending ones, in the order of the deploy.
"""

import json
from pathlib import Path
import sys

import script_intake as intake

ROOT = Path(__file__).resolve().parents[1]
CHAINS = {
    "cutover": ("ledger_before", "pending_before"),
    "store": ("ledger_store_before", "pending_store_before"),
}


def ledger(plan: intake.JsonObject, chain: str, root: Path = ROOT) -> dict[str, object]:
    files: dict[int, str] = {}
    for path in (root / "crates" / chain / "migrations").glob("*.sql"):
        version = int(path.name.split("_")[0])
        if version in files:
            raise ValueError(f"{path.name} has the version of {files[version]}")
        files[version] = path.name

    def filename(version: object, label: str) -> str:
        if type(version) is not int:
            raise ValueError(f"{label} must be an integer")
        if version not in files:
            raise ValueError(f"{label} has no matching {chain} migration file")
        return files[version]

    applied_key, pending_key = CHAINS[chain]
    applied: list[list[str]] = []
    for index, item in enumerate(intake.require_list(plan, applied_key, label="plan")):
        label = f"plan.{applied_key}[{index}]"
        row = intake.expect_object(item, label=label)
        if not intake.require_bool(row, "success", label=label):
            raise ValueError(f"the {chain} ledger has a failed migration")
        version = intake.require_int(row, "version", label=label)
        applied.append([filename(version, f"{label}.version"), intake.require_str(row, "sha384", label=label)])
    pending = intake.require_list(plan, pending_key, label="plan")
    return {
        "runner": "sqlx",
        "applied": applied,
        "pending": [filename(version, f"plan.{pending_key}[{i}]") for i, version in enumerate(pending)],
    }


def main(plan_path: str, folder: str) -> None:
    raw = Path(plan_path).read_text(encoding="utf-8")
    plan = intake.expect_object(intake.parse_json(raw), label="plan")
    if (intake.require_str(plan, "mode", label="plan") != "plan"
            or intake.require_str(plan, "migration_target", label="plan") != "production"):
        raise ValueError("this is not a plan for production")
    ledgers = {chain: ledger(plan, chain) for chain in CHAINS}
    for chain, data in ledgers.items():
        (Path(folder) / f"{chain}.json").write_text(json.dumps(data), encoding="utf-8")


if __name__ == "__main__":
    try:
        main(*sys.argv[1:])
    except (ValueError, RecursionError) as exc:
        sys.exit(f"::error::{exc}")
