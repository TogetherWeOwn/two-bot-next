"""Coverage guard regressions: local fixtures only, no Discord or databases."""

from collections import Counter
import copy
import json
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
import unittest

from check_soak_checklist import (check_script_refs, check_verification, delta_rows, parity_rows,
                                  render, libtest_names, validate)

ROOT = Path(__file__).resolve().parents[1]

class SoakChecklistTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.parity = (ROOT / "docs/parity.md").read_text()
        cls.checklist = json.loads((ROOT / "docs/soak-checklist.json").read_text())

WRAPPED = "python3 scripts/cargo_cache.py run -- test "
FIXTURE = {
    "Cargo.toml": """
        [workspace]
        members = ["crates/demo"]
    """,
    "crates/demo/Cargo.toml": """
        [package]
        name = "demo"
    """,
    "crates/demo/src/lib.rs": """
        //! #[test] fn doc_ghost() {}
        /* outer /* nested #[test] fn block_ghost() {} */ still a comment } */
        pub mod outer;
        #[path = "elsewhere/renamed.rs"]
        mod moved;
        const RAW: &str = r##"{ "#[test] fn raw_ghost() {}" "##;
        const OPEN: char = '{';
        fn helper<'a>(x: &'a str) -> &'a str { let _ = "} #[test] fn string_ghost"; x }
        #[cfg(test)]
        mod tests {
            #[test]
            fn unit() {}
            fn not_a_test() {
                #[test]
                fn nested_hidden() {}
            }
            proptest::proptest! {
                #[test]
                fn property(x in 0..1u8) { let _ = x; }
            }
        }
    """,
    "crates/demo/src/outer.rs": """
        mod inner;
        #[tokio::test(flavor = "current_thread")]
        async fn outer_async() {}
    """,
    "crates/demo/src/outer/inner.rs": "#[test] fn deep() {}",
    "crates/demo/src/elsewhere/renamed.rs": """
        mod sibling;
        #[test] fn moved_test() {}
    """,
    "crates/demo/src/elsewhere/sibling.rs": "#[test] fn sib() {}",
    "crates/demo/tests/smoke.rs": """
        mod support;
        #[test] fn smoke_case() {}
    """,
    "crates/demo/tests/support/mod.rs": """
        pub mod nested;
        #[test] fn support_case() {}
    """,
    "crates/demo/tests/support/nested.rs": "#[test] fn nested_case() {}",
    "crates/demo/tests/multi/main.rs": "#[test] fn multi_case() {}",
}

class AutomatedVerificationTests(unittest.TestCase):
    """Automated rows must name a real package, test target and test (offline)."""

    @classmethod
    def setUpClass(cls):
        cls.parity = (ROOT / "docs/parity.md").read_text()
        cls.checklist = json.loads((ROOT / "docs/soak-checklist.json").read_text())
        cls.fixture = tempfile.TemporaryDirectory()
        cls.root = Path(cls.fixture.name)
        for name, source in FIXTURE.items():
            (cls.root / name).parent.mkdir(parents=True, exist_ok=True)
            (cls.root / name).write_text(textwrap.dedent(source))

    @classmethod
    def tearDownClass(cls):
        cls.fixture.cleanup()

    def rewritten(self, entry_id, old, new):
        data = copy.deepcopy(self.checklist)
        entry = next(e for e in data["entries"] if e["id"] == entry_id)
        self.assertIn(old, entry["verification"])
        entry["verification"] = entry["verification"].replace(old, new)
        return data

class DeltaChecklistTests(unittest.TestCase):
    """Parity §12 additions and §13 non-dropped ledger rows (B4 gate)."""

    @classmethod
    def setUpClass(cls):
        cls.parity = (ROOT / "docs/parity.md").read_text()
        cls.checklist = json.loads((ROOT / "docs/soak-checklist.json").read_text())

    def line(self, needle):
        return next(line for line in self.parity.splitlines() if needle in line)

    def carded_line(self):
        """Any ledger row still `carded`; rows leave that status as they port."""
        return next(
            line for line in self.parity.splitlines()
            if line.startswith("| [") and " | carded | " in line
        )

    def entry(self, data, entry_id):
        return next(e for e in data["entries"] if e["id"] == entry_id)

    def without_entry(self, entry_id):
        data = copy.deepcopy(self.checklist)
        data["entries"] = [e for e in data["entries"] if e["id"] != entry_id]
        return data

class ScriptReferenceTests(unittest.TestCase):
    """Operative script paths in checklist evidence resolve unless marked historical."""

    @classmethod
    def setUpClass(cls):
        cls.parity = (ROOT / "docs/parity.md").read_text()
        cls.checklist = json.loads((ROOT / "docs/soak-checklist.json").read_text())

    def test_live_script_citation_resolves(self):
        check_script_refs({"id": "fixture", "action": "Read `.github/scripts/daily-digest.cjs`."})

if __name__ == "__main__":
    unittest.main()
