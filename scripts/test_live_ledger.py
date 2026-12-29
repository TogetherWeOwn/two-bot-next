"""The ledger files that the live check of a production deploy reads."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().with_name("live_ledger.py")
sys.path.insert(0, str(SCRIPT.parent))
import script_intake as intake

CUTOVER = {"0001_a.sql": 1, "0002_b.sql": 2, "0004_c.sql": 4}
STORE = {"0003_d.sql": 3}


def row(version: int, success: bool = True) -> dict[str, object]:
    return {"version": version, "success": success, "sha384": f"{version:096x}"}


class LiveLedger(unittest.TestCase):
    def write(self, extra: tuple[str, ...] = (), /, **plan: object) -> str | list[intake.JsonValue]:
        plan = {"mode": "plan", "migration_target": "production",
                "ledger_before": [row(1), row(2)], "pending_before": [4],
                "ledger_store_before": [row(3)], "pending_store_before": [], **plan}
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "scripts").mkdir()
            script = root / "scripts" / SCRIPT.name
            for name in (SCRIPT.name, "script_intake.py"):
                (root / "scripts" / name).write_text(SCRIPT.with_name(name).read_text())
            for chain, names in (("cutover", [*CUTOVER, *extra]), ("store", STORE)):
                (root / "crates" / chain / "migrations").mkdir(parents=True)
                for name in names:
                    (root / "crates" / chain / "migrations" / name).touch()
            (root / "plan.json").write_text(json.dumps(plan))
            done = subprocess.run(
                [sys.executable, str(script), str(root / "plan.json"), folder],
                capture_output=True, text=True, timeout=30, check=False,
            )
            if done.returncode:
                return done.stderr
            return [intake.parse_json((root / f"{chain}.json").read_text()) for chain in ("cutover", "store")]

    def test_names_what_each_chain_has_and_lacks(self):
        expected: list[dict[str, object]] = [
            {"runner": "sqlx", "applied": [["0001_a.sql", row(1)["sha384"]], ["0002_b.sql", row(2)["sha384"]]], "pending": ["0004_c.sql"]},
            {"runner": "sqlx", "applied": [["0003_d.sql", row(3)["sha384"]]], "pending": []},
        ]
        self.assertEqual(self.write(), [intake.expect_object(value) for value in expected])

    def test_missing_field_names_the_row_without_a_traceback(self) -> None:
        bad = row(2)
        del bad["sha384"]
        error = self.write(ledger_before=[row(1), bad])
        self.assertEqual(error, "::error::plan.ledger_before[1] missing required field 'sha384'\n")

    def test_pending_version_rejects_boolean(self) -> None:
        self.assertEqual(self.write(pending_before=[True]), "::error::plan.pending_before[0] must be an integer\n")

    def test_stops_on_a_plan_that_does_not_describe_production(self):
        cases: dict[str, dict[str, object]] = {
            "another mode": {"mode": "apply"}, "another database": {"migration_target": "staging"},
            "a failed migration": {"ledger_before": [row(1), row(2, False)]},
            "an applied migration without a file": {"ledger_before": [row(1), row(9)]},
            "no ledger": {"ledger_store_before": None},
        }
        for name, plan in cases.items():
            with self.subTest(name):
                self.assertIsInstance(self.write(**plan), str)

    def test_stops_when_two_files_share_a_version(self):
        self.assertIn("has the version of", self.write(("0002_twin.sql",)))


if __name__ == "__main__":
    unittest.main()
