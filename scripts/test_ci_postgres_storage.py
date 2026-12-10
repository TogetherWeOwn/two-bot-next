"""Offline regressions for the disposable check service's storage contract."""

import contextlib
import io
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import textwrap
import unittest
from unittest import mock

WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/check.yml"
WORKFLOW_TEXT = WORKFLOW.read_text()
NEXTEST_WORKFLOW = (
    Path(__file__).resolve().parents[1] / ".github/workflows/reusable-rust-nextest.yml"
)
NEXTEST_WORKFLOW_TEXT = NEXTEST_WORKFLOW.read_text()
# The four Rust test lanes (rust-tests, coverage-shard, ignored-db-stores,
# ignored-db-runtime) each run their own copy of this service; the stores
# service is the storage reference. Normal integration and coverage also need
# a JSON collector for the log-reader regression; pin that instrumentation below.
SERVICES = [part.split("    steps:\n", 1)[0] for part in WORKFLOW_TEXT.split("      agent-testdb:\n")[1:]]
SERVICE = SERVICES[2]
TOKENS = shlex.split(SERVICE.split("        options: >-\n", 1)[1])
OPTIONS = dict(zip(TOKENS[::2], TOKENS[1::2]))
VERIFY_TAILS = WORKFLOW_TEXT.split("      - name: Verify disposable Postgres defaults\n")[1:]
PREPARE_TAILS = WORKFLOW_TEXT.split("      - name: Prepare isolated test databases\n")[1:]
SCRIPTS = [
    textwrap.dedent(tail.split("python3 - <<'PY'\n", 1)[1].split("\n          PY", 1)[0])
    for tail in VERIFY_TAILS
]
PREPARES = [tail.split("\n      - name: ", 1)[0] for tail in PREPARE_TAILS]
NEXTEST_VERIFY_TAILS = NEXTEST_WORKFLOW_TEXT.split("      - name: Verify disposable Postgres defaults\n")[1:]
NEXTEST_SCRIPT = textwrap.dedent(
    NEXTEST_VERIFY_TAILS[0].split("python3 - <<'PY'\n", 1)[1].split("\n          PY", 1)[0]
)
POSTGRES_LANES = ("rust-tests", "coverage-shard", "ignored-db-stores", "ignored-db-runtime")
# Coverage legs need earlier checkpoints on the same 1 GiB tmpfs. Only
# its WAL targets differ; all five probes must enforce the same safety checks.
WAL_BUDGETS = {
    "rust-tests": ("128MB", "32MB"),
    "coverage-shard": ("128MB", "32MB"),
    "ignored-db-stores": ("512MB", "64MB"),
    "ignored-db-runtime": ("512MB", "64MB"),
    "nextest": ("512MB", "64MB"),
}
PROBES = list(zip(POSTGRES_LANES, SCRIPTS)) + [("nextest", NEXTEST_SCRIPT)]

def job_text(job_key):
    """Raw text of one top-level job block in check.yml."""
    lines = WORKFLOW_TEXT.splitlines(keepends=True)
    start = next(
        i for i, line in enumerate(lines)
        if re.match(rf"^  {re.escape(job_key)}:\s*$", line)
    )
    taken = []
    for line in lines[start + 1:]:
        if line.strip() and re.match(r"^  \S", line):
            break
        taken.append(line)
    return "".join(taken)
EXPECTED = {
    "data_directory": "/var/lib/postgresql/18/docker",
    "fsync": "on",
    "full_page_writes": "on",
    "synchronous_commit": "on",
}

def expected_settings(lane):
    max_wal, min_wal = WAL_BUDGETS[lane]
    return EXPECTED | {"max_wal_size": max_wal, "min_wal_size": min_wal}

class PostgresStorageTests(unittest.TestCase):

    def test_failed_probe_cannot_claim_defaults_verified(self):
        for lane, script in PROBES:
            with (
                self.subTest(lane=lane),
                mock.patch.dict(os.environ, {}, clear=True),
                mock.patch("subprocess.check_output", side_effect=subprocess.CalledProcessError(1, "psql")),
                self.assertRaises(subprocess.CalledProcessError),
            ):
                exec(compile(script, str(WORKFLOW), "exec"), {})

if __name__ == "__main__":
    unittest.main()
