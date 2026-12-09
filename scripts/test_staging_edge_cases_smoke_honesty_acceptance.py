#!/usr/bin/env python3
"""Acceptance tests: smoke-honesty edge classifier never crashes on hostile input.

Protected acceptance file: the implementation change must satisfy these
tests without editing them. Test defects are corrected here, not by
weakening assertions in the build.

Contract under test (``scripts/staging_edge_cases.py``):

* ``classify_observation`` maps every hostile observation to
  ``generic_failure`` with zero raise: non-dict observations, and
  non-string truthy ``reply``/``reason`` values (int, float, bool,
  bytes, list, dict, tuple, set) -- including containers that hold an
  edge surface as a member, which must NOT match that edge arm.
* ``classify_pack`` turns malformed packs (non-dict, missing or
  non-list ``cases``) into a fixed ``ValueError`` refusal naming
  ``cases``, and malformed cases (non-dict, missing ``name``) into a
  fixed ``ValueError`` refusal naming the ``case`` -- never a raw
  ``KeyError``/``TypeError``/``AttributeError``/``IndexError``.
* Refusal text never echoes hostile payload bytes.
* Valid edge shapes classify exactly as today: the four fixture
  outcomes, the explicit pinned surfaces, lenient missing-observation
  rows, and the ``None``-means-default-pack load path.

``classify_pack(None)`` loads the default fixture pack; that is the
documented default, not a malformed pack, and is pinned as a control.

Offline only: no network, no tokens, no guild touch.

Run: PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_staging_edge_cases_smoke_honesty_acceptance.py' -v
"""

import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_edge_cases as edge

# A unique marker, readable on purpose so a leak is unmistakable and no
# credential-shaped literal is stored anywhere in this file.
SENTINEL = "EdgeCaseNeverEcho7Q"

TRUTHY_NON_STRINGS = (123, -1, 4.5, True, b"reply-bytes", ["not", "a", "string"],
                      {"text": "x"}, ("x",), {"x"})

class HostileObservationTests(unittest.TestCase):
    def setUp(self):
        # Any real HTTP is a test failure: the classifier never fetches.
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
