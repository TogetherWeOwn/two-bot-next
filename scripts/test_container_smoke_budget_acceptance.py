#!/usr/bin/env python3

import contextlib
import importlib.util
import io
import os
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

_spec = importlib.util.spec_from_file_location(
    "test_container_smoke_base", Path(__file__).with_name("test_container_smoke.py")
)
_base = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_base)

smoke = _base.smoke
DockerFixture = _base.DockerFixture
parked_readyz_body = _base.parked_readyz_body

MAX_DIAGNOSTIC_LINE = 300
TEN_GIB = 10 * 1024 * smoke.MIB
HUGE = 2**62
NONPOSITIVE = (0, -1, -100, -2147483648)
OVER_CAP = (TEN_GIB, 1099511627776, HUGE)

def refusal_tokens(flag):
    return (flag,)

class BudgetAcceptanceTests(unittest.TestCase):
    def setUp(self):
        self.fixture = DockerFixture()
        self.clock = 0
        self.http_calls = []
        parked = parked_readyz_body()

        def http(url):
            self.http_calls.append(url)
            if url.endswith("/readyz"):
                return (503, parked)
            return (200, {"status": "ok"})

        self.http = http

    def tick(self):
        self.clock += 1
        return self.clock

    def run_cli(self, argv):
        error = None
        docker_calls = []

        def counting_docker(*args, **kwargs):
            docker_calls.append((args, kwargs))
            return self.fixture(*args, **kwargs)

        with patch.object(smoke, "docker", counting_docker), patch.object(
            smoke, "http_response", side_effect=lambda url: self.http(url)
        ), patch.object(smoke.time, "monotonic", side_effect=self.tick), patch.object(
            smoke.time, "sleep"
        ), patch.dict(
            os.environ, {"GITHUB_STEP_SUMMARY": ""}
        ), patch.object(
            sys, "argv", argv
        ), contextlib.redirect_stdout(
            io.StringIO()
        ) as out, contextlib.redirect_stderr(
            io.StringIO()
        ) as err:
            try:
                smoke.main()
            except BaseException as caught:
                error = caught
        return error, out.getvalue(), err.getvalue(), docker_calls

    def run_budget_cli(self, image_max=None, binary_max=None):
        argv = ["container-smoke.py", "two-bot:fixture"]
        if image_max is not None:
            argv += ["--image-max-bytes", str(image_max)]
        if binary_max is not None:
            argv += ["--binary-max-bytes", str(binary_max)]
        return self.run_cli(argv)

    def assert_refuses_before_docker(self, error, out, err, calls, value, flag, label):
        self.assertIsInstance(
            error, SystemExit, f"unusable budget must exit, not return, in case {label}"
        )
        code = error.code
        self.assertIsInstance(code, str, f"exit code must be text in case {label}")
        self.assertTrue(
            code.startswith("FAIL container smoke:"),
            f"refusal must use the FAIL container smoke contract in case {label}: {code!r}",
        )
        self.assertLessEqual(
            len(code), MAX_DIAGNOSTIC_LINE, f"refusal line is unbounded in case {label}"
        )
        lowered = code.lower()
        self.assertIn(
            flag, lowered, f"refusal does not name {flag} in case {label}: {code!r}"
        )
        self.assertTrue(
            any(token in lowered for token in ("refus", "invalid", "must be", "positive")),
            f"refusal lacks fixed vocabulary in case {label}: {code!r}",
        )
        if value is not None and value >= TEN_GIB:
            self.assertNotIn(
                str(value), code, f"refusal echoes the supplied budget in case {label}"
            )
        self.assertEqual(
            calls, [], f"refusal must precede any Docker call in case {label}: {calls!r}"
        )
        self.assertEqual(
            self.http_calls, [], f"refusal must precede any HTTP read in case {label}"
        )
        self.assertNotIn("Traceback", out + err, f"traceback printed in case {label}")

    def assert_passes_through(self, error, out, err, calls, label):
        self.assertIsNone(error, f"sane budget must pass, got {error!r} in case {label}")
        self.assertGreater(len(calls), 0, f"sane budget never reached Docker in case {label}")
        self.assertEqual(calls[0][0][:2], ("image", "inspect"))
        self.assertIn("SIGTERM exits 0", out, f"smoke did not complete in case {label}")

    def assert_budget_comparison(self, error, out, err, calls, fragment, label):
        self.assertIsInstance(
            error, SystemExit, f"Tiny budget must exit nonzero in case {label}"
        )
        code = str(error.code)
        self.assertIn(
            fragment, code, f"Tiny budget did not reach comparison in case {label}: {code!r}"
        )
        self.assertGreater(len(calls), 0, f"Tiny budget never reached Docker in case {label}")
        self.assertNotIn("Traceback", out + err, f"traceback printed in case {label}")

    def test_control_default_budgets_pass_through(self):
        error, out, err, calls = self.run_cli(["container-smoke.py", "two-bot:fixture"])
        self.assert_passes_through(error, out, err, calls, "control-defaults")

if __name__ == "__main__":
    unittest.main()
