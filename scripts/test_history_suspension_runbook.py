#!/usr/bin/env python3
"""Run the history suspension checks exactly as docs/runbook.md prints them.

`gh` is a stand-in that serves made-up pages. Nothing leaves this machine.
"""

import json
import os
import re
import shutil
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

RUNBOOK = Path(__file__).resolve().parents[1] / "docs" / "runbook.md"
SECTION = "#### 1. Suspend every history command\n"
# Like the real one: a single page without --paginate, and one array with --slurp.
FAKE_GH = """#!/usr/bin/env python3
import json, os, sys
pages, fails = json.loads(os.environ["GH_PAGES"]), os.environ.get("GH_FAILS")
assert sys.argv[1] == "api" and any("/runs?per_page=100" in a for a in sys.argv), sys.argv
if "--paginate" not in sys.argv:
    pages = pages[:1]
out = ",".join(pages)
print("[" + out + "]" if "--slurp" in sys.argv else out)
sys.exit(1 if fails else 0)
"""


def command(marker):
    section = RUNBOOK.read_text().split(SECTION)[1].split("\n#### ")[0]
    blocks = re.findall(r"^ *```sh\n(.*?)^ *```$", section, re.M | re.S)
    (block,) = [b for b in blocks if marker in b]
    return textwrap.dedent(block)


def runs(count, **status):
    """`count` runs, newest first. `n5="queued"` gives the fifth another status."""
    return [
        {"id": 9000 - n, "status": status.get(f"n{n}", "completed")} for n in range(1, count + 1)
    ]


def pages(rows, total=None):
    total = len(rows) if total is None else total
    parts = [rows[i : i + 100] for i in range(0, len(rows), 100)] or [[]]
    return [json.dumps({"total_count": total, "workflow_runs": part}) for part in parts]


class HistorySuspension(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        gh = self.tmp / "gh"
        gh.write_text(FAKE_GH)
        gh.chmod(0o755)

    def shell(self, text, **env):
        env = {**os.environ, "PATH": f"{self.tmp}:{os.environ['PATH']}", **env}
        return subprocess.run(
            ["bash", "-c", text], env=env, capture_output=True, text=True, timeout=60
        )

    def drain(self, answer, fails=""):
        return self.shell(command("--paginate"), GH_PAGES=json.dumps(answer), GH_FAILS=fails)

    def test_it_passes_only_when_every_run_on_every_page_is_completed(self):
        for count in (0, 1, 100, 101, 250):
            done = self.drain(pages(runs(count)))
            self.assertEqual(
                (done.returncode, done.stdout), (0, f"drained, {count} runs read\n"), done.stderr
            )

    def test_an_unfinished_run_behind_the_first_hundred_stops_it(self):
        for place in (1, 100, 101, 200, 250):
            for status in ("queued", "in_progress", "waiting", "requested", "pending"):
                done = self.drain(pages(runs(250, **{f"n{place}": status})))
                self.assertNotEqual(done.returncode, 0, (place, status))
                self.assertEqual(done.stdout, "")
                self.assertIn(f"not drained: {9000 - place} {status}", done.stderr)

    def test_a_bad_or_incomplete_answer_never_passes(self):
        full = pages(runs(250))
        moved = pages(runs(250))[:2] + pages(runs(251), total=251)[2:]
        unknown = pages(runs(250, n150=None))
        cases = {
            "last page missing": full[:2],
            "first page missing": full[1:],
            "a page twice": [full[0], full[0], full[2]],
            "count changed on the way": moved,
            "status missing": unknown,
            "error page": [full[0], json.dumps({"message": "Server Error"})],
            "no count": [json.dumps({"workflow_runs": []})],
            "text instead of JSON": ["<html>"],
            "cut off": [full[0], full[1][:-20]],
            "nothing": [],
        }
        for name, answer in cases.items():
            done = self.drain(answer)
            self.assertNotEqual(done.returncode, 0, name)
            self.assertEqual(done.stdout, "", name)
        done = self.drain(full, fails="yes")
        self.assertNotEqual(done.returncode, 0, "the request failed after its last page")
        self.assertEqual(done.stdout, "")

    def test_the_process_check_sees_every_history_command(self):
        check = command("pgrep")
        wait = ["-c", "read"]  # one process that waits for its input
        for name in ("backfill", "backfill-messages", "backfill-metadata"):
            for argv in (
                [f"/made-up/{name}", *wait],
                ["bash", *wait, "cargo", "run", "--bin", name],
            ):
                running = subprocess.Popen(
                    argv, executable=shutil.which("bash"), stdin=subprocess.PIPE
                )
                with running:
                    try:
                        seen = self.shell(check).stdout
                    finally:
                        running.kill()
                self.assertIn(f"{running.pid} ", seen, argv)
                self.assertIn("exit 0", seen)
                self.assertNotIn(f"{running.pid} ", self.shell(check).stdout)


if __name__ == "__main__":
    unittest.main()
