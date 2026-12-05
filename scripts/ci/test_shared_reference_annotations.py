"""Pin the verified version annotations beside shared immutable references."""

from pathlib import Path
import re
import unittest


WORKFLOWS = Path(__file__).resolve().parents[2] / ".github/workflows"


class SharedReferenceAnnotationTests(unittest.TestCase):
    def test_verified_annotations_match_pinned_references(self):
        references = (
            ("daily-digest.yml", "actions/calver", "8059ac2b121b63443db656b1e10e927b8af8133c", "v0.12.1", 2),
            ("review-rules.yml", ".github/workflows/review-rules.yml", "8059ac2b121b63443db656b1e10e927b8af8133c", "v0.12.1", 1),
            ("test-guard.yml", ".github/workflows/test-guard.yml", "8059ac2b121b63443db656b1e10e927b8af8133c", "v0.12.1", 1),
        )
        for filename, path, sha, version, count in references:
            with self.subTest(workflow=filename):
                text = (WORKFLOWS / filename).read_text()
                pattern = rf"^\s*(?:-\s*)?uses:\s*TogetherWeOwn/\.github/{re.escape(path)}@([^\s]+)(?:\s+#\s*(\S+))?\s*$"
                self.assertEqual(re.findall(pattern, text, re.MULTILINE), [(sha, version)] * count)

    def test_size_callers_keep_distinct_immutable_workflows(self):
        text = (WORKFLOWS / "pr-size.yml").read_text()
        text += "\n" + (WORKFLOWS / "supply-chain.yml").read_text()
        calls = re.findall(
            r"^\s*uses:\s*TogetherWeOwn/\.github/\.github/workflows/"
            r"(pr-size(?:-gate|-weekly)?\.yml)@([^\s]+)",
            text,
            re.MULTILINE,
        )
        sha = "649943c1ed8a1af8f8760e075f3923237dd72e50"
        self.assertRegex(sha, r"\A[0-9a-f]{40}\Z")
        self.assertCountEqual(calls, [
            ("pr-size-gate.yml", sha),
            ("pr-size-weekly.yml", sha),
        ])
