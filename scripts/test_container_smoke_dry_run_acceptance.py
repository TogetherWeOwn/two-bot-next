#!/usr/bin/env python3

import contextlib
import importlib.util
import io
import os
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

_spec = importlib.util.spec_from_file_location(
    "container_smoke_dry_run_acceptance_target",
    Path(__file__).with_name("container-smoke.py"),
)
smoke = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(smoke)

IMAGE = "dry-run-plan.invalid/demo:acceptance"

def run_main(argv):
    stdout, stderr = io.StringIO(), io.StringIO()
    with (
        patch.dict(os.environ, {}, clear=True),
        patch.object(sys, "argv", argv),
        contextlib.redirect_stdout(stdout),
        contextlib.redirect_stderr(stderr),
    ):
        try:
            result = smoke.main()
        except SystemExit as exited:
            code = exited.code if exited.code is not None else 0
            return code, stdout.getvalue(), stderr.getvalue()
    if result in (None, 0):
        return 0, stdout.getvalue(), stderr.getvalue()
    return result, stdout.getvalue(), stderr.getvalue()

@contextlib.contextmanager
def no_mutations():
    calls = []

    def refuse_docker(*args, **kwargs):
        calls.append(("docker", args))
        raise AssertionError(f"docker called during --dry-run: {args!r}")

    def refuse_subprocess(*args, **kwargs):
        calls.append(("subprocess", args))
        raise AssertionError(f"subprocess called during --dry-run: {args!r}")

    def refuse_http(*args, **kwargs):
        calls.append(("http", args))
        raise AssertionError("HTTP called during --dry-run")

    with (
        patch.object(smoke, "docker", side_effect=refuse_docker),
        patch("subprocess.run", side_effect=refuse_subprocess),
        patch("http.client.HTTPConnection", side_effect=refuse_http),
    ):
        yield calls


class LiveBehaviorControls(unittest.TestCase):

    def test_unknown_flag_still_rejected(self):
        code, _, _ = run_main(["container-smoke.py", "img", "--bogus-flag-xyz"])
        self.assertNotEqual(code, 0, "unknown flags must still be rejected")

if __name__ == "__main__":
    unittest.main()
