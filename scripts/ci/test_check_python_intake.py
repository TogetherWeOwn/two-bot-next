"""Bad and good fixtures for the Python intake ratchet."""

import importlib.util
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("check_python_intake", Path(__file__).with_name("check-python-intake.py"))
guard = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(guard)

class IntakeRatchetTests(unittest.TestCase):

    def test_existing_uses_stay_at_baseline_and_safe_calls_pass(self):
        before = "import json\nold = json.loads(data)\n"
        after = """\
from script_intake import decode_json, no_redirect_opener
import json
old = json.loads(data)
new = decode_json(payload)
opener = no_redirect_opener()
payload = json.dumps(new)
"""
        self.assertEqual(list(guard.additions(before, after, "scripts/read.py")), [])
        self.assertEqual(list(guard.additions(before, after + "json.loads(data)\n",
                                              "scripts/read.py")), [(7, "json.loads")])

    def git(self, root, *args):
        return subprocess.check_output(["git", *args], cwd=root, text=True)

    def commit(self, root):
        self.git(root, "add", ".")
        self.git(root, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.org",
                 "-c", "commit.gpgsign=false", "commit", "-qm", "fixture")
