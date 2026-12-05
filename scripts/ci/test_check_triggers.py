"""Lock the check workflow's pull_request trigger surface.

GitHub fires `pull_request` on opened/synchronize/reopened by default; label,
assignment, review-request and close events never run this workflow. Draft
heads and eligible Markdown changes run the affected checks. Other ready,
up-to-date heads run the full suite a tree-identical main push can reuse.
`ready_for_review` lets an eligible head run that full suite. check.yml never
reads the PR title or body, so adding `edited` would re-run (and, via
cancel-in-progress, restart) the matrix on an unchanged SHA. Title re-lint on
`edited` lives in supply-chain.yml, where it belongs.

Guards (indentation aware, stdlib only, hermetic, no GitHub needed):
- pull_request fires exactly on opened/synchronize/reopened/ready_for_review
  and nothing else: no `edited` (title/body edits cannot change a result
  here) and no label events (they would cancel an in-progress run).
- no paths/branches filter on the trigger: a filtered trigger leaves
  required checks pending (see scripts/ci/test_required_checks.py).
- push to main, the weekly Sunday schedule and manual dispatch stay available.
- concurrency still cancels superseded PR runs instead of stacking them.
"""

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/check.yml"

REQUIRED_PR_TYPES = ["opened", "synchronize", "reopened", "ready_for_review"]
# Same-SHA metadata events that must never re-run the matrix here.
BANNED_PR_TYPES = {"edited", "labeled", "unlabeled", "converted_to_draft"}
# A paths/branches filter on the trigger leaves required checks pending.
PENDING_FILTERS = {"paths", "paths-ignore", "branches", "branches-ignore"}


def section_lines(text, header, indent):
    """Return the raw lines belonging to the block opened by `header`."""
    lines = text.splitlines()
    start = next(i for i, line in enumerate(lines) if line.strip() == header)
    base = len(lines[start]) - len(lines[start].lstrip())
    body = []
    for line in lines[start + 1:]:
        if not line.strip():
            continue
        depth = len(line) - len(line.lstrip())
        if depth <= base and re.match(r"^\s*\S", line):
            break
        body.append(line)
    return body, base


def flow_list(value):
    return [item.strip().strip("'\"") for item in value.strip().strip("[]").split(",")]


class CheckTriggerSurfaceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = WORKFLOW.read_text()

    def on_block(self):
        on_block, _ = section_lines(self.text, "on:", 0)
        return on_block

    def pr_types(self):
        on_block = self.on_block()
        pr_line = next(line for line in on_block if re.match(r"^\s*pull_request:\s*$", line))
        pr_indent = len(pr_line) - len(pr_line.lstrip())
        types_line = next(
            line for line in on_block
            if len(line) - len(line.lstrip()) > pr_indent and line.strip().startswith("types:")
        )
        return flow_list(types_line.split("types:", 1)[1])

    def test_pull_request_types_are_the_default_triple_plus_ready(self):
        self.assertEqual(self.pr_types(), REQUIRED_PR_TYPES)

    def test_same_sha_metadata_events_do_not_rerun_the_matrix(self):
        # `edited` and label events keep the head SHA and check.yml reads
        # neither the title nor labels, so those runs can only burn minutes
        # and, via cancel-in-progress, delay time-to-green. Converting back
        # to draft cannot make a head need fewer checks.
        self.assertFalse(set(self.pr_types()) & BANNED_PR_TYPES)

    def test_ready_for_review_runs_the_full_suite_on_the_final_head(self):
        # A ready event lets an up-to-date head run the full suite that a
        # tree-identical main push can reuse.
        self.assertIn("ready_for_review", self.pr_types())
        self.assertIn('"$PR_DRAFT" == false', self.text)

    def test_new_head_sha_events_are_covered(self):
        # Required checks report per head SHA; a new SHA that triggers no run
        # leaves the gate pending. Every new SHA arrives via opened (new PR)
        # or synchronize (new push), so both must stay.
        types = self.pr_types()
        self.assertIn("opened", types)
        self.assertIn("synchronize", types)

    def test_trigger_has_no_pending_forever_filters(self):
        on_block = self.on_block()
        start = next(i for i, line in enumerate(on_block)
                     if re.match(r"^\s*pull_request:\s*$", line))
        pr_indent = len(on_block[start]) - len(on_block[start].lstrip())
        keys = set()
        for line in on_block[start + 1:]:
            depth = len(line) - len(line.lstrip())
            if depth <= pr_indent:
                break
            if depth == pr_indent + 2 and re.match(r"^\s*[a-z-]+:", line):
                keys.add(line.strip().split(":", 1)[0])
        self.assertFalse(keys & PENDING_FILTERS, f"filtered trigger leaves checks pending: {keys}")

    def test_push_schedule_and_dispatch_untouched(self):
        on_block = self.on_block()
        push_line = next(line for line in on_block if re.match(r"^\s*push:\s*$", line))
        push_indent = len(push_line) - len(push_line.lstrip())
        branches_line = next(
            line for line in on_block
            if len(line) - len(line.lstrip()) > push_indent and line.strip().startswith("branches:")
        )
        self.assertEqual(flow_list(branches_line.split("branches:", 1)[1]), ["main"])
        schedule, _ = section_lines(self.text, "schedule:", 2)
        self.assertEqual(
            [line.strip() for line in schedule],
            ["- cron: '9 4 * * 0'"],
            "the full-matrix schedule must run Sundays at 04:09 UTC",
        )
        self.assertTrue(
            any(re.match(r"^\s*workflow_dispatch:\s*$", line) for line in on_block),
            "manual dispatch (single-core flake validation) must stay",
        )

    def test_concurrency_cancels_superseded_runs(self):
        concurrency_block, _ = section_lines(self.text, "concurrency:", 0)
        group_line = next(line for line in concurrency_block if line.strip().startswith("group:"))
        group = group_line.split("group:", 1)[1]
        self.assertIn("github.event.pull_request.number", group)
        self.assertIn("github.event_name", group)
        cancel_line = next(line for line in concurrency_block if line.strip().startswith("cancel-in-progress:"))
        # Cancel only PR runs: main pushes, the weekly schedule and manual
        # dispatches share this workflow and must never cancel each other.
        self.assertEqual(
            cancel_line.split("cancel-in-progress:", 1)[1].strip(),
            "${{ github.event_name == 'pull_request' }}",
        )


if __name__ == "__main__":
    unittest.main()
