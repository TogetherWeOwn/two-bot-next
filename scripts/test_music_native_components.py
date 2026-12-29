"""The music worker's component record must name every patch its image applies."""

import sys
from pathlib import Path
import re
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import script_intake as intake

WORKER = Path(__file__).resolve().parents[1] / "crates/music-worker"


class NativeComponentsTest(unittest.TestCase):
    def test_every_applied_patch_is_recorded_on_its_component(self) -> None:
        dockerfile = (WORKER / "Dockerfile").read_text()
        applied: set[tuple[str, str]] = set(re.findall(r"patch -p1 --fuzz=0 -d (\S+) < /native-patches/(\S+)", dockerfile))
        self.assertEqual({name for _, name in applied}, {path.name for path in (WORKER / "native").glob("*.patch")})
        raw = (WORKER / "native-components.json").read_text()
        recorded: set[tuple[str, str]] = set()
        for value in intake.expect_list(intake.parse_json(raw), label="native-components.json"):
            component = intake.expect_object(value, label="component")
            pedigree = intake.optional_object(component, "pedigree")
            if pedigree is None or not intake.has_field(pedigree, "patches"):
                continue
            name = intake.require_str(component, "name", label="component")
            for patch in intake.require_list(pedigree, "patches", label="pedigree"):
                diff = intake.require_object(intake.expect_object(patch), "diff", label="patch")
                url = intake.require_str(diff, "url", label="patch.diff")
                recorded.add((name, Path(url).name))
        self.assertEqual(applied, recorded)


if __name__ == "__main__":
    unittest.main()
