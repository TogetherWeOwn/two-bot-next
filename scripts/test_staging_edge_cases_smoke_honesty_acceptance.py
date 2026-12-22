#!/usr/bin/env python3

import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_edge_cases as edge

SENTINEL = "EdgeCaseNeverEcho7Q"

TRUTHY_NON_STRINGS = (123, -1, 4.5, True, b"reply-bytes", ["not", "a", "string"],
                      {"text": "x"}, ("x",), {"x"})

class HostileObservationTests(unittest.TestCase):
    def setUp(self):
        guard = mock.patch("urllib.request.OpenerDirector.open",
                           side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)

    def test_non_dict_observations_classify_generic_failure(self):
        for observation in (None, 0, 123, 4.5, True, "reply text", b"reply-bytes",
                            [], ["x"], (), ("x",), {1, 2}, {edge.UNRANKED_LABEL}):
            with self.subTest(observation=repr(observation)):
                self.assertEqual(edge.classify_observation(observation),
                                 edge.GENERIC_FAILURE)

class HostilePackTests(unittest.TestCase):
    def setUp(self):
        guard = mock.patch("urllib.request.OpenerDirector.open",
                           side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)

    def assert_fixed_cases_refusal(self, pack, label):
        with self.assertRaises(ValueError, msg=f"no fixed cases refusal in {label}") as caught:
            edge.classify_pack(pack)
        self.assertIn("cases", str(caught.exception),
                      f"pack refusal does not name cases in {label}")
        self.assertNotIn(SENTINEL, str(caught.exception),
                         f"pack refusal echoes hostile bytes in {label}")

    def assert_fixed_case_refusal(self, pack, label):
        with self.assertRaises(ValueError, msg=f"no fixed case refusal in {label}") as caught:
            edge.classify_pack(pack)
        self.assertIn("case", str(caught.exception).lower(),
                      f"case refusal does not name the case in {label}")
        self.assertNotIn(SENTINEL, str(caught.exception),
                         f"case refusal echoes hostile bytes in {label}")

    def test_packs_without_cases_are_fixed_refusals(self):
        for pack in ({}, {"version": 1}, {"version": 1, "evil": SENTINEL}):
            with self.subTest(pack=repr(pack)):
                self.assert_fixed_cases_refusal(pack, repr(pack))

class ValidShapeControls(unittest.TestCase):
    def setUp(self):
        guard = mock.patch("urllib.request.OpenerDirector.open",
                           side_effect=AssertionError("network access in a unit test"))
        guard.start()
        self.addCleanup(guard.stop)
        self.pack = edge.load_pack()

if __name__ == "__main__":
    unittest.main()
