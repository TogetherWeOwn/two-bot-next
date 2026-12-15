import copy
import json
import unittest
from pathlib import Path

import music_candidate
from music_candidate import Refused, refusal_text, verify

PINNED = json.loads((Path(music_candidate.__file__).resolve().parents[2] / "wrangler/staging/b3-candidates.json").read_text())
BASELINE = PINNED["baseline"]["commit"]


def has_pinned_commits():
    return music_candidate.git("cat-file", "-t", BASELINE) == "commit"


@unittest.skipUnless(has_pinned_commits(), "pinned commits are not in this clone")
class MusicCandidate(unittest.TestCase):
    def test_each_pinned_revision_matches_its_recorded_source(self):
        for name, entry in PINNED.items():
            self.assertEqual(verify(name, PINNED), entry["commit"])

    def test_a_wrong_revision_is_refused(self):
        cases = {
            "unknown name": ("main", PINNED),
            "other commit, same paths": ("baseline", {"baseline": {**PINNED["baseline"], "commit": PINNED["candidate"]["commit"]}}),
            "missing commit": ("baseline", {"baseline": {**PINNED["baseline"], "commit": "0" * 40}}),
            "missing path": ("baseline", {"baseline": {**PINNED["baseline"], "trees": {"wrangler": PINNED["baseline"]["trees"]["wrangler"]}}}),
        }
        for case, (name, manifest) in cases.items():
            with self.subTest(case), self.assertRaises(Refused):
                verify(name, manifest)

    def test_only_the_candidate_shows_a_member_why_music_was_refused(self):
        self.assertEqual(refusal_text(PINNED["candidate"]["commit"]), {
            "slash_command_403": "You need to be in the voice channel and have permission to use music there.",
            "card_button_refused": "You don't have permission to use music in <#{room}>.",
            "evidence": "pinned source, not a Discord client",
        })
        baseline = refusal_text(BASELINE)
        self.assertEqual([baseline["slash_command_403"], baseline["card_button_refused"]], [None, None])

    def test_the_player_is_identical_and_the_command_handler_differs(self):
        trees = {name: entry["trees"] for name, entry in PINNED.items()}
        self.assertEqual(trees["baseline"]["crates/music-worker"], trees["candidate"]["crates/music-worker"])
        self.assertNotEqual(trees["baseline"]["wrangler"], trees["candidate"]["wrangler"])
        changed = copy.deepcopy(PINNED)
        changed["candidate"]["trees"]["crates/music-worker"] = "f" * 40
        with self.assertRaises(Refused):
            verify("candidate", changed)


if __name__ == "__main__":
    unittest.main()
