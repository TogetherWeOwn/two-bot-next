"""Offline fixtures for the `incident` issue sink; stdlib only, no network.

Run: PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_incident_issue.py' -v
"""

import importlib
import re
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
sink = importlib.import_module("incident_issue")

ENV = {"GITHUB_TOKEN": "offline-token-not-a-secret", "GITHUB_REPOSITORY": "owner/repo"}
KEY = "synthetic-user-flow:staging"

class FakeGitHub:
    """Stands in for sink._request; records (method, path, body)."""

    def __init__(self, open_issues=(), created=None):
        self.open_issues = list(open_issues)
        self.created = {"number": 9} if created is None else created
        self.calls = []

    def __call__(self, method, path, token, body=None):
        assert token == ENV["GITHUB_TOKEN"]
        self.calls.append((method, path, body))
        if method == "GET":
            page = int(re.search(r"[?&]page=(\d+)", path).group(1))
            return self.open_issues[(page - 1) * 100:page * 100]
        if path.endswith("/issues"):
            return self.created
        return {}

class IncidentIssueTests(unittest.TestCase):
    def run_with(self, fake, func, *args):
        with mock.patch.object(sink, "_request", side_effect=fake):
            return func(ENV, *args)

    def test_alert_finds_an_older_keyed_issue_past_the_first_page(self):
        newer = [{"number": 500 - n, "body": sink.marker("other:check")} for n in range(150)]
        fake = FakeGitHub(newer + [{"number": 7, "body": sink.marker(KEY)}])
        self.assertEqual(self.run_with(fake, sink.open_incident, KEY, "title", "body"), ("commented", 7))
        self.assertEqual([call[0] for call in fake.calls], ["GET", "GET", "POST"])

if __name__ == "__main__":
    unittest.main()
