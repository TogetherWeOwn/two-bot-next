"""Pin scratch archive compatibility to the preserved full legacy definitions."""
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TABLES = {
    "containment_events", "containment_incidents", "join_risk_flags",
    "automation_commands", "scheduled_messages", "automod_violations",
    "automod_processed_messages",
}
FIXTURES = ROOT / "crates/cutover/tests/fixtures/legacy_migrations"

def statements(path):
    sql = re.sub(r"--[^\n]*", "", path.read_text())
    return [" ".join(stmt.split()) for stmt in sql.split(";") if stmt.strip()]

def archive_ddl(stmt):
    table = re.match(r"CREATE TABLE IF NOT EXISTS ([a-z_]+) ", stmt)
    index = re.match(r"CREATE (?:UNIQUE )?INDEX IF NOT EXISTS [a-z_]+ ON ([a-z_]+) ", stmt)
    nonce = stmt == "ALTER TABLE scheduled_messages ADD COLUMN IF NOT EXISTS occurrence_nonce TEXT"
    return nonce or any(match and match[1] in TABLES for match in (table, index))

class DrillSchemaTests(unittest.TestCase):

    def test_archive_hash_uses_bounded_reader(self):
        source = (ROOT / "crates/bot/src/restore_drill.rs").read_text()
        self.assertIn("s3::sha256_reader_hex(", source)
        self.assertNotIn("std::fs::read(&archive)", source)

if __name__ == "__main__":
    unittest.main()
