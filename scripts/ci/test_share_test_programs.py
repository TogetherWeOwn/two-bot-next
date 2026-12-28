from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest

from share_test_programs import LONG, ROOT

SCRIPT = Path(__file__).with_name("share_test_programs.py")


class ShareTestProgramsTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.crate = Path(folder.name) / "crates/made-up"
        (self.crate / "tests/it").mkdir(parents=True)
        (self.crate / "tests/it/main.rs").write_text('#[path = "../integration_tests.rs"]\nmod suites;\n')
        (self.crate / "tests/integration_tests.rs").write_text("mod already_shared;\n")

    def share(self, files, extra="", **more):
        for name, text in files.items():
            path = self.crate / "tests" / name
            path.parent.mkdir(exist_ok=True)
            path.write_text(text)
        entries = "".join(f'    {{ name = "{Path(name).stem}", path = "tests/{name}" }},\n'
                          for name in files if "/" not in name)
        (self.crate / "Cargo.toml").write_text(
            f'test = [\n    {{ name = "it", path = "tests/it/main.rs" }},\n{entries}{extra}]\n')
        return subprocess.run([sys.executable, str(SCRIPT), str(self.crate.parents[1])],
                              capture_output=True, text=True, timeout=60)

    def layout(self):
        manifest = tomllib.loads((self.crate / "Cargo.toml").read_text())
        suites = (self.crate / "tests/integration_tests.rs").read_text()
        return ({test["name"] for test in manifest["test"]} - {"it"},
                {line[4:-1] for line in suites.splitlines() if line.startswith("mod ")} - {"already_shared"})

    def test_an_ordinary_file_moves_and_stays_registered_once(self):
        self.assertEqual(self.share({"plain.rs": "#[test] fn works() {}\n"}).returncode, 0)
        self.assertEqual(self.layout(), (set(), {"plain"}))
        self.assertIn('#[path = "plain.rs"]\nmod plain;', (self.crate / "tests/integration_tests.rs").read_text())

    def test_process_wide_state_and_crate_roots_stay_separate(self):
        files = {
            "environment.rs": 'fn f() { std::env::set_var("A", "b"); }\n',
            "logs.rs": "fn f() { tracing::subscriber::set_global_default(x); }\n",
            "restarts.rs": "fn f() { std::env::current_exe(); }\n",
            "root.rs": "use crate::support::Thing;\n",
        }
        self.share(files)
        self.assertEqual(self.layout(), ({"environment", "logs", "restarts", "root"}, set()))

    def test_a_program_with_its_own_lock_stays_separate(self):
        self.share({"database_roles.rs": "#[test] fn works() {}\n"})
        self.assertEqual(self.layout(), ({"database_roles"}, set()))

    def test_a_long_file_stays_separate_and_exists(self):
        self.share({"rollback_erased_members.rs": "#[test] fn works() {}\n"})
        self.assertEqual(self.layout(), ({"rollback_erased_members"}, set()))
        manifest = tomllib.loads((ROOT / "crates/cutover/Cargo.toml").read_text())
        self.assertLessEqual(LONG, {test["name"] for test in manifest["test"]})

    def test_a_helper_module_counts_as_part_of_the_file(self):
        self.share({
            "nested.rs": "mod support;\n",
            "support/mod.rs": "pub mod capture;\n",
            "support/capture.rs": "fn f() { tracing::subscriber::set_global_default(x); }\n",
            "by_path.rs": '#[path = "support/capture.rs"]\nmod capture;\n',
            "lost.rs": "mod missing;\n",
        })
        self.assertEqual(self.layout(), ({"nested", "by_path", "lost"}, set()))

    def test_attributes_do_not_hide_a_helper_module(self):
        helper = "fn f() { tracing::subscriber::set_global_default(x); }\n"
        self.share({
            "above.rs": "#[cfg(test)]\n#[allow(dead_code)]\nmod one;\n",
            "beside.rs": "#[cfg(test)] #[allow(dead_code)] pub mod two;\n",
            "path_beside.rs": '#[path = "support/three.rs"] #[cfg(test)]\nmod three;\n',
            "one/mod.rs": helper, "two/mod.rs": helper, "support/three.rs": helper,
        })
        self.assertEqual(self.layout(), ({"above", "beside", "path_beside"}, set()))

    def test_a_long_line_of_attributes_finishes(self):
        self.share({"many.rs": "#[" + "]#[" * 60 + "\n"})
        self.assertEqual(self.layout(), (set(), {"many"}))

    def test_an_entry_with_its_own_settings_stays_separate(self):
        self.share({}, '    { name = "own", path = "tests/own.rs", harness = false },\n')
        self.assertEqual(self.layout(), ({"own"}, set()))

    def test_a_list_it_cannot_edit_safely_is_an_error(self):
        (self.crate / "tests/odd.rs").write_text("")
        result = self.share({}, '    { path = "tests/odd.rs", name = "odd" },\n')
        self.assertNotEqual(result.returncode, 0)


if __name__ == "__main__":
    unittest.main()
