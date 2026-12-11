from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]

SCOPED_FILES = [
    "crates/bot/src/command_runtime.rs",
    "crates/bot/src/schedule_runtime.rs",
    "crates/bot/src/scheduled_jobs.rs",
    "crates/bot/src/main.rs",
    "crates/bot/src/moderation_recent_command.rs",
]

RAW_ERROR_FIELD = re.compile(r"\berror\s*=\s*[?%]")
RAW_ERROR_SHORTHAND = re.compile(r"[(,]\s*[%?](?:e|err|error)\s*[,)]")

class DbErrorLintTests(unittest.TestCase):

    def test_db_log_helpers_exist(self):
        source = (ROOT / "crates/bot/src/db_log.rs").read_text()
        for helper in [
            "pub(crate) fn db_class",
            "pub(crate) fn feed_store_class",
            "pub(crate) fn quota_write_class",
            "pub(crate) fn leveling_class",
            "pub(crate) fn channel_response_class",
            "pub(crate) fn discord_class",
        ]:
            with self.subTest(helper=helper):
                self.assertIn(helper, source)

if __name__ == "__main__":
    unittest.main()
