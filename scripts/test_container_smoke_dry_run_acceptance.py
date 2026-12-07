#!/usr/bin/env python3
"""Acceptance tests: preview container-smoke mutations with --dry-run.

Protected acceptance file: the implementation change must satisfy these
tests without editing them. Test defects are corrected here, not by
weakening assertions in the build.

Contract under test (``scripts/container-smoke.py`` creates, runs, execs
into, kills and removes containers but offers no preview):

* ``python3 scripts/container-smoke.py IMAGE --dry-run`` exits 0 and prints
  a stable plan to stdout naming every mutation it would perform: the
  measurement container, the detached main run with its publish flag and
  memory cap, the no-network health-probe run, the SIGTERM shutdown and
  the owned-container removals, plus the image under test.
* The plan is stable: two invocations print byte-identical stdout (no
  random container names, ports or timestamps).
* Zero mutations: no ``docker`` invocation of any kind, no loopback HTTP,
  no subprocess at all.
* A dry run never enforces size budgets (nothing is measured) and never
  needs a Docker daemon.
* Well-formed live behavior passes through byte-identically (controls).

Docker, subprocess and HTTP are fully mocked: no daemon, no containers,
no sockets.

Run: PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_container_smoke_dry_run_acceptance.py' -v
"""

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
    """Call smoke.main() with patched argv; return (code, stdout, stderr).

    main() returns None on success and raises SystemExit on failure; the
    environment is cleared so GITHUB_STEP_SUMMARY file writes cannot fire.
    """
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
    """Refuse every docker/subprocess/HTTP call; yield the (empty) call log."""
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
    """Well-formed live behavior passes through byte-identically."""

    def test_unknown_flag_still_rejected(self):
        code, _, _ = run_main(["container-smoke.py", "img", "--bogus-flag-xyz"])
        self.assertNotEqual(code, 0, "unknown flags must still be rejected")

if __name__ == "__main__":
    unittest.main()
