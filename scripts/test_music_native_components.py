"""The music worker's component record must name every patch its image applies."""

import json
from pathlib import Path
import re
import unittest

WORKER = Path(__file__).resolve().parents[1] / "crates/music-worker"


class NativeComponentsTest(unittest.TestCase):
    def test_every_applied_patch_is_recorded_on_its_component(self):
        dockerfile = (WORKER / "Dockerfile").read_text()
        applied = set(re.findall(r"patch -p1 --fuzz=0 -d (\S+) < /native-patches/(\S+)", dockerfile))
        self.assertEqual({name for _, name in applied}, {path.name for path in (WORKER / "native").glob("*.patch")})
        recorded = {
            (component["name"], Path(patch["diff"]["url"]).name)
            for component in json.loads((WORKER / "native-components.json").read_text())
            for patch in component.get("pedigree", {}).get("patches", [])
        }
        self.assertEqual(applied, recorded)


if __name__ == "__main__":
    unittest.main()
