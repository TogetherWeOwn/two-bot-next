#!/usr/bin/env python3

import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

_spec = importlib.util.spec_from_file_location(
    "test_runtime_image_evidence_base",
    Path(__file__).with_name("test-runtime-image-evidence.py"),
)
_base = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_base)

evidence = _base.evidence
ImageFixture = _base.ImageFixture
FakeDocker = _base.FakeDocker
IMAGE_ID = _base.IMAGE_ID
SOURCE_SHA = _base.SOURCE_SHA
METADATA = _base.METADATA

BODY_SENTINEL = "InspectBody" + "NeverEcho" + "7Q"
MAX_DIAGNOSTIC_LINE = 300

def scratch_dir():
    base = os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR") or os.environ.get("RUNNER_TEMP")
    return tempfile.TemporaryDirectory(dir=base)

def write_provenance(directory):
    (directory / "image-id.txt").write_text(IMAGE_ID + "\n")
    (directory / "source-sha.txt").write_text(SOURCE_SHA + "\n")

class InspectStub:

    def __init__(self, stdout, returncode=0, stderr=b""):
        self.stdout = stdout
        self.returncode = returncode
        self.stderr = stderr
        self.calls = []

    def __call__(self, *args, timeout=30):
        self.calls.append(args)
        if args[:2] == ("image", "inspect"):
            return subprocess.CompletedProcess(args, self.returncode, self.stdout, self.stderr)
        raise AssertionError(f"unexpected docker call after failed inspection: {args!r}")

class InspectAcceptanceTests(unittest.TestCase):
    def collect_with(self, stdout):
        stub = InspectStub(stdout)
        with scratch_dir() as temporary:
            directory = Path(temporary)
            write_provenance(directory)
            with patch.object(evidence, "docker", stub):
                try:
                    report = evidence.collect("two-bot:fixture", directory)
                except BaseException as error:
                    self.fail(
                        f"collect() raised {type(error).__name__}: {error} "
                        "instead of returning collection_error"
                    )
                written = json.loads((directory / "runtime-image-evidence.json").read_text())
            self.assertEqual(written, report)
            return report, stub

    def main_with(self, stdout):
        stub = InspectStub(stdout)
        with scratch_dir() as temporary:
            directory = Path(temporary)
            write_provenance(directory)
            with patch.object(evidence, "docker", stub), patch.object(
                sys, "argv", ["runtime-image-evidence.py", "two-bot:fixture", str(directory)]
            ), contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(
                io.StringIO()
            ) as err:
                try:
                    evidence.main()
                except SystemExit as stop:
                    error = stop
                except BaseException as raised:
                    self.fail(
                        f"main() raised {type(raised).__name__}: {raised} "
                        "instead of SystemExit(collection_error)"
                    )
                else:
                    self.fail("main() must exit nonzero with collection_error")
            written = json.loads((directory / "runtime-image-evidence.json").read_text())
            return error, out.getvalue(), err.getvalue(), written, stub

    def assert_collection_error(self, report, stub, label):
        self.assertIs(report["complete"], False, f"report must be incomplete in case {label}")
        self.assertNotIn("filesystem", report, f"no filesystem on failed inspection in case {label}")
        self.assertIn("collection_error", report, f"no collection_error in case {label}")
        message = report["collection_error"]
        self.assertIsInstance(message, str)
        self.assertLessEqual(
            len(message), MAX_DIAGNOSTIC_LINE, f"collection_error is unbounded in case {label}"
        )
        lowered = message.lower()
        self.assertIn("inspect", lowered, f"collection_error does not name inspection in case {label}: {message!r}")
        self.assertTrue(
            any(token in lowered for token in ("unpars", "fail", "invalid", "malform")),
            f"collection_error lacks fixed vocabulary in case {label}: {message!r}",
        )
        self.assertNotIn(
            BODY_SENTINEL, message, f"collection_error echoes Docker stdout in case {label}"
        )
        self.assertEqual(
            stub.calls,
            [("image", "inspect", "two-bot:fixture")],
            f"failed inspection must stop before containers in case {label}: {stub.calls!r}",
        )

    def assert_clean_exit(self, error, out, err, written, stub, label):
        self.assertIsInstance(error, SystemExit)
        code = error.code
        self.assertIsInstance(code, str)
        self.assertEqual(code, written["collection_error"])
        self.assertLessEqual(len(code), MAX_DIAGNOSTIC_LINE)
        self.assertNotIn(BODY_SENTINEL, code + out + err)
        self.assertNotIn("Traceback", out + err, f"traceback printed in case {label}")
        self.assertIs(written["complete"], False)
        self.assertEqual(stub.calls, [("image", "inspect", "two-bot:fixture")])

    def test_non_json_inspect_becomes_collection_error(self):
        for stdout in (
            b"not json " + BODY_SENTINEL.encode(),
            b"\xff\xfe" + BODY_SENTINEL.encode(),
            b"",
            b"   \n  ",
        ):
            with self.subTest(stdout=stdout[:12]):
                report, stub = self.collect_with(stdout)
                self.assert_collection_error(report, stub, f"non-json-{stdout[:12]!r}")

if __name__ == "__main__":
    unittest.main()
