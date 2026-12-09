"""Offline staging-smoke edge-case fixtures; stdlib only, no network access."""

import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_edge_cases as edge  # noqa: E402

REPO = Path(__file__).resolve().parent.parent

class EdgeCaseTests(unittest.TestCase):
    def setUp(self):
        # Any real HTTP is a test failure: the classifier never fetches.
        guard = mock.patch("urllib.request.OpenerDirector.open",
                           side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        self.pack = edge.load_pack()

    def test_every_fixture_classifies_to_its_expected_outcome(self):
        for name, outcome, expected in edge.classify_pack(self.pack):
            with self.subTest(fixture=name):
                self.assertEqual(outcome, expected)

    def test_unknown_shapes_fall_closed_to_generic_failure(self):
        self.assertEqual(edge.classify_observation({}), edge.GENERIC_FAILURE)
        self.assertEqual(edge.classify_observation(None), edge.GENERIC_FAILURE)
        self.assertEqual(
            edge.classify_observation({"reply": "not registered in the staging guild"}),
            edge.GENERIC_FAILURE)

if __name__ == "__main__":
    unittest.main()
