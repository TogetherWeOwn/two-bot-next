import copy
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import music_candidate
from music_candidate import Refused, refusal_text, verify

PINNED = json.loads((Path(music_candidate.__file__).resolve().parents[2] / "wrangler/staging/b3-candidates.json").read_text())
REFUSAL = 'const NOT_PERMITTED: &str = "No."; StatusCode::FORBIDDEN if play || matches!(control, Control::Resume | Control::Previous) => { Ok(Reply::NotPermitted)'
CARD = "export const notPermitted = (channel: string) => `Not in ${channel}.`;"


def has_pinned_commits():
    return all(music_candidate.git("cat-file", "-t", entry["commit"]) == "commit" for entry in PINNED.values())


class SyntheticSource(unittest.TestCase):
    """A throwaway repository, so the rejections run in any checkout, shallow ones included."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        environment = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.com",
                       "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.com"}
        self.run_git = lambda *args: subprocess.run(["git", "-C", str(self.root), *args], check=True, capture_output=True,
                                                    text=True, env=environment).stdout.strip()
        self.run_git("init", "--quiet")
        self.commit = self.revision(worker=True)
        self.without_worker = self.revision(worker=False)
        root = mock.patch.object(music_candidate, "ROOT", self.root)
        root.start()
        self.addCleanup(root.stop)

    def revision(self, worker):
        files = {"wrangler/src/music/guild.ts": CARD, "crates/bot/src/music_commands.rs": REFUSAL}
        if worker:
            files["crates/music-worker/src/main.rs"] = "fn main() {}"
        self.run_git("rm", "-r", "--quiet", "--ignore-unmatch", ".")
        for path, text in files.items():
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            (self.root / path).write_text(text)
        self.run_git("add", ".")
        self.run_git("commit", "--quiet", "--allow-empty", "-m", "revision")
        return self.run_git("rev-parse", "HEAD")

    def pin(self, commit):
        return {"commit": commit, "trees": {path: self.run_git("rev-parse", f"{commit}:{path}") for path in music_candidate.PATHS}}

    def test_a_pin_verifies_only_its_recorded_source(self):
        good = self.pin(self.commit)
        self.assertEqual(verify("candidate", {"candidate": good}), self.commit)
        cases = {
            "unknown name": ("main", {"candidate": good}),
            "other commit, same trees": ("candidate", {"candidate": {**good, "commit": self.without_worker}}),
            "missing commit": ("candidate", {"candidate": {**good, "commit": "0" * 40}}),
            "missing path": ("candidate", {"candidate": {**good, "trees": {"wrangler": good["trees"]["wrangler"]}}}),
            "another tree": ("candidate", {"candidate": {**good, "trees": {**good["trees"], "crates/music-worker": "f" * 40}}}),
            # The commit has no player at all, so Git's lookup fails: a null pin must not match that failure.
            "null tree for a path the commit lacks": ("candidate", {"candidate": {"commit": self.without_worker,
                "trees": {**self.pin(self.commit)["trees"], "crates/music-worker": None,
                          "wrangler": self.run_git("rev-parse", f"{self.without_worker}:wrangler"),
                          "crates/bot/src/music_commands.rs": self.run_git("rev-parse", f"{self.without_worker}:crates/bot/src/music_commands.rs")}}}),
            "a tree that is not an object ID": ("candidate", {"candidate": {**good, "trees": {**good["trees"], "wrangler": "HEAD"}}}),
        }
        for case, (name, manifest) in cases.items():
            with self.subTest(case), self.assertRaises(Refused):
                verify(name, manifest)

    def test_the_text_comes_from_the_source_and_an_unreadable_source_is_refused(self):
        self.assertEqual(refusal_text(self.commit), {"slash_command_403": "No.", "card_button_refused": "Not in {room}.",
                                                     "evidence": "pinned source, not a Discord client"})
        # Git still resolves the path to its recorded object, but the object itself is gone.
        blob = self.run_git("rev-parse", f"{self.commit}:wrangler/src/music/guild.ts")
        (self.root / ".git/objects" / blob[:2] / blob[2:]).unlink()
        self.assertEqual(self.run_git("rev-parse", f"{self.commit}:wrangler/src/music/guild.ts"), blob)
        with self.assertRaises(Refused):
            refusal_text(self.commit)


@unittest.skipUnless(has_pinned_commits(), "the baseline and candidate commits are not both in this clone")
class PinnedRevisions(unittest.TestCase):
    def test_each_pinned_revision_matches_its_recorded_source(self):
        for name, entry in PINNED.items():
            self.assertEqual(verify(name, PINNED), entry["commit"])

    def test_only_the_candidate_shows_a_member_why_music_was_refused(self):
        self.assertEqual(refusal_text(PINNED["candidate"]["commit"]), {
            "slash_command_403": "You need to be in the voice channel and have permission to use music there.",
            "card_button_refused": "You don't have permission to use music in <#{room}>.",
            "evidence": "pinned source, not a Discord client",
        })
        baseline = refusal_text(PINNED["baseline"]["commit"])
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
