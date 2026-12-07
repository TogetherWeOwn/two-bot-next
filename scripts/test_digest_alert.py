#!/usr/bin/env python3
"""Offline tests for digest_alert.py: missing-digest alert content and refusals.

No network: delivery is stubbed in-process. Run:
PYTHONDONTWRITEBYTECODE=1 python3 scripts/test_digest_alert.py -v
"""

import importlib.util
import os
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "digest_alert", Path(__file__).with_name("digest_alert.py"))
alert = importlib.util.module_from_spec(spec)
spec.loader.exec_module(alert)

SHA = "0123456789abcdef0123456789abcdef01234567"
RUN_LINK = "https://github.com/o/r/actions/runs/1"

class BuildContentTest(unittest.TestCase):

    def test_missing_prev_reads_none(self):
        content = alert.build_content(SHA, "", RUN_LINK)
        self.assertIn("prev none", content)

class MainTest(unittest.TestCase):
    def run_main(self, args, env, side_effect=None):
        with patch.dict(os.environ, env, clear=False):
            for key in ("GITHUB_TOKEN", "RUN_ID", "GITHUB_RUN_ID",
                        "GITHUB_REPOSITORY", "GITHUB_SERVER_URL"):
                os.environ.pop(key, None)
            os.environ.update(env)
            with patch.object(alert.incident_issue, "open_incident",
                              return_value=("opened", 7),
                              side_effect=side_effect) as opened:
                code = alert.main(args)
        return code, opened

if __name__ == "__main__":
    unittest.main()
