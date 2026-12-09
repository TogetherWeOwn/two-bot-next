"""Cutover watch-checkpoint regressions: canned /readyz only, no network or databases."""

import contextlib
import io
import json
from pathlib import Path
import sys
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cutover_watch_checkpoint as checkpoint  # noqa: E402
import production_deploy as deploy_gate  # noqa: E402
import rollback_readiness_probe as probe  # noqa: E402

SHA = "0123456789abcdef0123456789abcdef01234567"
OTHER_SHA = "f" * 40
BUILD_ID = "700-1"
PRODUCTION = "https://two-bot-next-production.example.workers.dev"

def readyz_body(*components, revision=SHA, build_id=BUILD_ID):
    return json.dumps({"components": [list(c) for c in components], "jobs": {},
                       "build_revision": revision, "build_id": build_id}).encode()

READY = (200, readyz_body(("process", "ready"), ("gateway", "ready"),
                          ("database", "ready"), ("token_invalid", "ready")))
PARKED = (503, readyz_body(("process", "ready"), ("gateway", "starting"),
                           ("database", "ready"), ("token_invalid", "ready")))
DB_DOWN = (503, readyz_body(("process", "ready"), ("gateway", "ready"),
                            ("database", "down"), ("token_invalid", "ready")))

def argv(*extra, sha=SHA, build_id=BUILD_ID, url=PRODUCTION, checkpoint_label="+15m"):
    return ["--checkpoint", checkpoint_label, "--expected-sha", sha,
            "--expected-build-id", build_id, "--production-url", url, *extra]

class CutoverWatchCheckpointTests(unittest.TestCase):
    def run_checkpoint(self, response, *extra, **kwargs):
        requested = []

        def fake(url):
            requested.append(url)
            if isinstance(response, Exception):
                raise response
            return response

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = checkpoint.main(argv(*extra, **kwargs), fetch_fn=fake)
        return code, out.getvalue().strip(), requested

    def test_ready_with_matching_identity_is_go(self):
        code, row, requested = self.run_checkpoint(READY)
        self.assertEqual(code, 0)
        self.assertIn("| +15m checkpoint |", row)
        self.assertIn("`readyz` / `revision`", row)
        self.assertIn("revision matches the SHA", row)
        self.assertTrue(row.startswith("| "), row)
        self.assertTrue(row.endswith("| GO |"), row)
        self.assertEqual(requested, [PRODUCTION + "/readyz"])

    def test_revision_mismatch_is_extend(self):
        body = readyz_body(("process", "ready"), ("gateway", "ready"),
                           ("database", "ready"), ("token_invalid", "ready"),
                           revision=OTHER_SHA)
        code, row, _ = self.run_checkpoint((200, body))
        self.assertEqual(code, 1)
        self.assertIn("does not match the deployed SHA", row)
        self.assertTrue(row.endswith("| EXTEND |"), row)
        self.assertNotIn("\n", row)
        self.assertEqual(row.count("|"), 6, row)

    def test_malformed_remote_identity_is_fixed_extend_without_echo(self):
        # Runtime-built marker: it cannot match a literal in the script, so its
        # absence proves the remote value never reached the row.
        marker = "sg%s%s%d" % ("ni", "p", id(object()))
        evils = [
            {"revision": "ab|cd\nef" + marker, "build_id": BUILD_ID},
            {"revision": "line1\nline2|" + marker, "build_id": BUILD_ID},
            {"revision": "ghp_" + marker + "A" * 32, "build_id": BUILD_ID},
            {"revision": "github_pat_" + marker, "build_id": BUILD_ID},
            {"revision": SHA, "build_id": "1|2\n" + marker},
            {"revision": SHA, "build_id": "xoxb-" + marker},
            {"revision": "A" * 36 + marker[:4], "build_id": BUILD_ID},
            {"revision": SHA[:39] + "|", "build_id": BUILD_ID},
            {"revision": SHA, "build_id": "run-1"},
        ]
        for evil in evils:
            with self.subTest(revision=evil["revision"][:12], build_id=evil["build_id"][:12]):
                body = readyz_body(("process", "ready"), ("gateway", "ready"),
                                   ("database", "ready"), ("token_invalid", "ready"),
                                   **evil)
                code, row, _ = self.run_checkpoint((200, body))
                self.assertEqual(code, 1, row)
                self.assertTrue(row.endswith("| EXTEND |"), row)
                self.assertIn("unexpected shape", row)
                # One intact row: no injected columns or line breaks, no echo.
                self.assertNotIn("\n", row)
                self.assertEqual(row.count("|"), 6, row)
                self.assertNotIn(marker, row)

    def test_parked_503_with_matching_identity_is_extend_not_go(self):
        code, row, _ = self.run_checkpoint(PARKED)
        self.assertEqual(code, 1)
        self.assertIn("parked, not acceptance", row)
        self.assertIn("revision matches the SHA", row)
        self.assertTrue(row.endswith("| EXTEND |"), row)

    def test_refuses_non_production_origins_without_a_request(self):
        for url in ("http://two-bot-next-production.example.workers.dev",
                    "https://two-bot-next-production.example.workers.dev:8443",
                    "https://user@two-bot-next-production.example.workers.dev",
                    "https://two-bot-next-production.example.workers.dev/readyz",
                    "https://two-bot-next-production.example.workers.dev/?x=1",
                    ""):
            with self.subTest(url=url):
                requested = []

                def fake(endpoint):
                    requested.append(endpoint)
                    return READY

                out = io.StringIO()
                with contextlib.redirect_stdout(out):
                    code = checkpoint.main(argv(url=url), fetch_fn=fake)
                self.assertEqual(code, 1)
                self.assertIn("EXTEND", out.getvalue())
                self.assertEqual(requested, [])

class DuplicateJsonKeysTests(unittest.TestCase):
    """Duplicate /readyz object keys refuse before any identity grading.

    Plain json.loads keeps the last duplicate, so a repeated
    build_revision could mask a stale container as this run's build.
    Every object at any depth is strict: identical repeats and both
    conflicting orders fail closed with fixed vocabulary.
    """

    COMPONENTS = [["process", "ready"], ["gateway", "ready"],
                  ["database", "ready"], ["token_invalid", "ready"]]

    def test_top_level_build_revision_duplicate_refused(self):
        comps = json.dumps(self.COMPONENTS)
        bodies = [
            # Conflicting: last-wins would read OTHER_SHA.
            '{"components": %s, "build_revision": "%s", "build_id": "%s", "build_revision": "%s"}'
            % (comps, SHA, BUILD_ID, OTHER_SHA),
            # Reversed: last-wins would read SHA and pass.
            '{"build_revision": "%s", "components": %s, "build_revision": "%s", "build_id": "%s"}'
            % (OTHER_SHA, comps, SHA, BUILD_ID),
            # Identical repeat still refuses.
            '{"components": %s, "build_revision": "%s", "build_id": "%s", "build_revision": "%s"}'
            % (comps, SHA, BUILD_ID, SHA),
        ]
        for raw in bodies:
            with self.subTest(raw=raw[:64]):
                with self.assertRaises(checkpoint.CheckpointError) as caught:
                    checkpoint.check_build_identity(raw.encode(), SHA, BUILD_ID)
                self.assertEqual(str(caught.exception),
                                 "/readyz carries duplicate JSON object keys")

if __name__ == "__main__":
    unittest.main()
