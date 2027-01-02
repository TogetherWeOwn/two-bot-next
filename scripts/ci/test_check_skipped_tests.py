"""Each test builds a small workspace with cargo, runs it as the Test job does and checks the result."""

import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_skipped_tests as check
sys.path.pop(0)

ROOT = Path(__file__).resolve().parents[2]
RUNNER = [sys.executable, str(ROOT / "scripts/ci/side_by_side.py")]
STORE = "crates/store"
OTHER = f"{STORE}/tests/other.rs"
ADDED = f"{STORE}/tests/added.rs"
BUILD = ["--workspace", "--lib", "--bins", "--test", "*"]


def manifest(*names, options=""):
    entries = "".join(f'    {{ name = "{name}", path = "tests/{name}.rs"{options} }},\n' for name in names)
    return (f'test = [\n    {{ name = "it", path = "tests/it/main.rs" }},\n{entries}]\n[package]\n'
            'autotests = false\nname = "two-bot-store"\nversion = "0.0.0"\nedition = "2021"\n[features]\ndb = []\n')


FILES = {
    "Cargo.toml": f'[workspace]\nmembers = ["{STORE}"]\nresolver = "2"\n',
    f"{STORE}/Cargo.toml": manifest("first", "other"),
    f"{STORE}/src/lib.rs": "/// ```\n/// assert!(true);\n/// ```\npub fn documented() {}\n",
    f"{STORE}/tests/it/main.rs": '#[path = "../integration_tests.rs"]\nmod suites;\n',
    f"{STORE}/tests/integration_tests.rs": "",
    f"{STORE}/tests/first.rs": "#[test]\nfn starts() {}\n",
    OTHER: "#[test]\nfn runs() {}\n",
}


class SkippedTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        folder = tempfile.TemporaryDirectory()
        cls.addClassCleanup(folder.cleanup)
        cls.root = Path(folder.name).resolve() / "checkout"
        cls.reports = cls.root.with_name("reports")
        cls.reports.mkdir()
        subprocess.run(["git", "init", "-q", cls.root], check=True)

    def write(self, files):
        for path in (self.root / STORE).rglob("*"):
            if path.is_file() and str(path.relative_to(self.root)) not in files:
                path.unlink()
        for path, text in files.items():
            file = self.root / path
            file.parent.mkdir(parents=True, exist_ok=True)
            # An unchanged file keeps its time, so cargo rebuilds only what a test changed.
            if not file.exists() or file.read_text(encoding="utf-8") != text:
                file.write_text(text, encoding="utf-8")
        subprocess.run(["git", "add", "-A", ":!target"], cwd=self.root, check=True)

    def cargo(self, *arguments, report=None, **environment):
        with open(self.reports / report if report else os.devnull, "w") as output:
            subprocess.run(["cargo", "test", *arguments], cwd=self.root, check=True, stdout=output,
                           stderr=subprocess.DEVNULL, env=os.environ | environment)

    def run_ci(self, files=None, runs=(BUILD,), share=False):
        """Do what the Test job does, and leave its three reports."""
        self.write(FILES | (files or {}))
        if share:
            subprocess.run([sys.executable, str(ROOT / "scripts/ci/share_test_programs.py"), str(self.root)],
                           check=True, stdout=subprocess.DEVNULL)
        self.cargo(*BUILD, "--no-run", "--message-format=json-render-diagnostics", report="messages")
        state = self.reports / "side-by-side"
        (state / "runs.jsonl").unlink(missing_ok=True)
        side_by_side = {"SIDE_BY_SIDE_DIR": str(state)}
        for arguments in runs:
            self.cargo(*arguments, CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=" ".join([*RUNNER, "start"]),
                       **side_by_side)
        subprocess.run([*RUNNER, "finish"], check=True, stdout=subprocess.DEVNULL, env=os.environ | side_by_side)
        self.cargo("--workspace", "--doc", "--", "--list", "--ignored", report="doc-tests")

    def check(self):
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            try:
                code = check.main(self.reports / "messages", self.reports / "side-by-side/runs.jsonl",
                                  self.reports / "doc-tests", self.root)
            except SystemExit as stop:
                code = stop.code
        return code, f"{output.getvalue()}{code}"

    def assert_passes(self, *arguments, **options):
        self.run_ci(*arguments, **options)
        code, output = self.check()
        self.assertEqual(code, 0, output)
        return output

    def assert_refused(self, files, *expected, **options):
        self.run_ci(files, **options)
        code, output = self.check()
        self.assertNotIn(code, (0, None), output)
        for text in expected:
            self.assertIn(text, output)

    def test_a_run_of_every_test_passes(self):
        for share in (False, True):
            with self.subTest(share=share):
                self.assertIn("CI ran all 2 tests", self.assert_passes(share=share))

    def test_an_ignored_test_is_refused_alone_and_grouped(self):
        for share in (False, True):
            with self.subTest(share=share):
                self.assert_refused({OTHER: "#[test]\n#[ignore]\nfn runs() {}\n"}, f"runs at {OTHER}:3 never runs",
                                    share=share)

    def test_a_test_included_from_another_file_type_is_refused(self):
        files = {
            ADDED: '#[path = "fixtures/extra.inc"]\nmod extra;\n',
            f"{STORE}/tests/fixtures/extra.inc": '#[test]\n#[ignore]\nfn should_run() { panic!("missed"); }\n',
        }
        self.assert_refused(files, f"no program compiles {ADDED}")
        files[f"{STORE}/Cargo.toml"] = manifest("first", "other", "added")
        self.assert_refused(files, "(test added): extra::should_run at crates/store/tests/fixtures/extra.inc")

    def test_a_generated_file_that_git_ignores_is_refused(self):
        generated = f"{STORE}/tests/generated.rs"
        files = {f"{STORE}/.gitignore": "/tests/generated.rs\n", generated: "#[test]\nfn should_run() {}\n"}
        self.assert_refused(files, f"no program compiles {generated}")
        files[f"{STORE}/Cargo.toml"] = manifest("first", "other", "generated")
        self.assert_passes(files)

    def test_every_way_to_ignore_a_test_is_refused(self):
        attributes = {
            "bare": "#[ignore]",
            "space_before_bracket": '#[ignore = "slow" ]',
            "space_after_hash": '# [ ignore = "slow"]',
            "raw_identifier": '#[r#ignore = "slow"]',
            "conditional": '#[cfg_attr(all(), doc = "]", ignore)]',
            "old_exception": '#[ignore = "red, TOG-22948; expires 2027-01-31; approved by pending"]',
        }
        source = "".join(f"#[test]\n{attribute}\nfn {name}() {{}}\n" for name, attribute in attributes.items())
        source += ("macro_rules! database_test { ($attribute:ident, $name:ident) => {\n"
                   "    #[test]\n    #[$attribute]\n    fn $name() {}\n} }\ndatabase_test!(ignore, from_a_macro);\n")
        self.assert_refused({OTHER: source}, *(f": {name} at {OTHER}" for name in (*attributes, "from_a_macro")))

    def test_an_ignored_doc_test_is_refused(self):
        lib = "/// ```ignore\n/// documented();\n/// ```\npub fn documented() {}\n"
        self.assert_refused({f"{STORE}/src/lib.rs": lib}, "the doc test crates/store/src/lib.rs - documented")

    def test_the_word_ignore_is_allowed_in_tests_that_run(self):
        self.assert_passes({OTHER: "// #[ignore]\n#[test]\nfn a() { let ignore = true; assert!(ignore); }\n"
                            '#[test]\nfn b() { assert_ne!("#[ignore]", r##"#[test] #[ignore] fn c() {}"##); }\n'})

    def test_a_test_that_the_arguments_leave_out_is_refused(self):
        files = {OTHER: "#[test]\nfn runs() {}\n#[test]\nfn alone() {}\n"}
        most = [*BUILD, "--", "--skip", "alone"]
        self.assert_refused(files, f"alone at {OTHER}:4 never runs, because of a `--skip`", runs=[most])
        self.assert_refused(files, f"runs at {OTHER}:2 never runs", runs=[[*BUILD, "alone"]])
        self.assert_passes(files, runs=[most, [*BUILD, "alone"]])

    def test_a_program_that_never_runs_is_refused(self):
        self.assert_refused({}, f"(test other): runs at {OTHER}", runs=[["--workspace", "--test", "first"]])

    def test_an_incomplete_report_is_refused(self):
        self.run_ci()
        for report, text, expected in (
            ("messages", "", "is empty"),
            ("messages", '{"reason":"build-finished","success":true}\n', "compiled no test program"),
            ("side-by-side/runs.jsonl", "", "is empty"),
            ("side-by-side/runs.jsonl", '["/made/up"]\n', "/made/up, which is not in cargo's messages"),
            ("doc-tests", "", "not a complete list of doc tests"),
        ):
            with self.subTest(report=report, text=text):
                path = self.reports / report
                before = path.read_text(encoding="utf-8")
                path.write_text(text, encoding="utf-8")
                code, output = self.check()
                path.write_text(before, encoding="utf-8")
                self.assertNotIn(code, (0, None))
                self.assertIn(expected, output)

    def test_a_program_that_does_not_list_every_test_is_refused(self):
        self.assert_refused({OTHER: "fn main() {}\n", f"{STORE}/Cargo.toml": manifest("first")
                             .replace("]\n[package]", '    { name = "other", path = "tests/other.rs", harness = false },\n]\n[package]')},
                            "did not list its tests")
        program = self.reports / "program"
        start = {"event": "discovery"}
        test = {"event": "discovered", "name": "a", "ignore": True}
        end = {"event": "completed", "total": 2, "ignored": 1}
        for lines in ((start, test, end), (start, test, test)):
            program.write_text("#!/bin/sh\n" + "".join(f"echo '{json.dumps(line)}'\n" for line in lines))
            program.chmod(0o755)
            with self.subTest(lines=lines), self.assertRaises(SystemExit):
                check.listed(program)

    def test_missing_cargo_or_listed_fields_report_clear_message(self):
        with self.assertRaises(SystemExit) as cargo_err:
            check.test_programs([{"profile": {"test": True}}], self.root)
        self.assertIn("missing required field 'reason'", str(cargo_err.exception))

        with self.assertRaisesRegex(ValueError, "listed test missing required field 'source_path'"):
            check.parse_listed_test({"name": "a", "ignore": False, "start_line": 1})


if __name__ == "__main__":
    unittest.main()
