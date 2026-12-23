"""Each test builds a small workspace with cargo, runs it as the Test job does and checks the result."""

import contextlib
import datetime
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_skipped_tests as check
sys.path.pop(0)

ROOT = Path(__file__).resolve().parents[2]
RUNNER = [sys.executable, str(ROOT / "scripts/ci/side_by_side.py")]
STORE = "crates/store"
AUDIT = f"{STORE}/tests/backfill_audit_log.rs"
OTHER = f"{STORE}/tests/other.rs"
ADDED = f"{STORE}/tests/added.rs"
NAME = "audit_rows_hold_ids_timestamps_enums_only"
PENDING = ('#[ignore = "the rate-limit client has no audit-log route yet, TOG-22948; '
           'expires 2027-01-31; approved by pending"]')
LISTED = f"#[test]\n{PENDING}\nfn {NAME}() {{ panic!() }}\n"
RUNS = f"#[test]\nfn {NAME}() {{}}\n"
BUILD = ["--workspace", "--lib", "--bins", "--test", "*"]


def suite(path):
    """The ignored tests of a real backfill file, with their own attributes and empty bodies."""
    tests = re.findall(r"^(#\[ignore[^\n]*\])\nasync fn (\w+)\(", (ROOT / path).read_text(encoding="utf-8"), re.M)
    return "".join(f"#[test]\n{attribute}\nfn {name}() {{ panic!() }}\n" for attribute, name in tests)


def manifest(*names, options=""):
    entries = "".join(f'    {{ name = "{name}", path = "tests/{name}.rs"{options} }},\n' for name in names)
    return (f'test = [\n    {{ name = "it", path = "tests/it/main.rs" }},\n{entries}]\n[package]\n'
            'autotests = false\nname = "two-bot-store"\nversion = "0.0.0"\nedition = "2021"\n[features]\ndb = []\n')


SUITES = [Path(path).stem for path in check.EXCEPTIONS]
FILES = {
    "Cargo.toml": f'[workspace]\nmembers = ["{STORE}"]\nresolver = "2"\n',
    f"{STORE}/Cargo.toml": manifest(*SUITES, "other"),
    f"{STORE}/src/lib.rs": "/// ```\n/// assert!(true);\n/// ```\npub fn documented() {}\n",
    f"{STORE}/tests/it/main.rs": '#[path = "../integration_tests.rs"]\nmod suites;\n',
    f"{STORE}/tests/integration_tests.rs": "",
    **{path: suite(path) for path in check.EXCEPTIONS},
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

    def check(self, today=datetime.date(2026, 12, 23)):
        output = io.StringIO()
        date = type("date", (datetime.date,), {"today": classmethod(lambda _: today)})
        with patch("datetime.date", date), contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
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

    def audit(self, new):
        self.assertEqual(FILES[AUDIT].count(LISTED), 1)
        return {AUDIT: FILES[AUDIT].replace(LISTED, new)}

    def test_the_backfill_exceptions_pass_and_stay_reported_as_unapproved(self):
        for share in (False, True):
            with self.subTest(share=share):
                self.assertIn("No maintainer has approved the 15 it left out", self.assert_passes(share=share))

    def test_an_exception_cannot_move_to_the_same_name_in_a_module(self):
        files = self.audit(f"{RUNS}mod different {{\n{LISTED}}}\n")
        for share in (False, True):
            with self.subTest(share=share):
                self.assert_refused(files, f"different::{NAME} at {AUDIT}",
                                    f"{NAME} is in EXCEPTIONS, but 0 tests", share=share)

    def test_an_exception_cannot_move_to_another_file(self):
        for name in ("unrelated", NAME):
            with self.subTest(name=name):
                files = {**self.audit(RUNS), OTHER: LISTED.replace(NAME, name)}
                self.assert_refused(files, f"{name} at {OTHER}", f"{NAME} is in EXCEPTIONS, but 0 tests")

    def test_an_exception_in_two_programs_is_refused(self):
        self.assert_refused({OTHER: '#[path = "backfill_audit_log.rs"]\nmod again;\n'}, f"again::{NAME} at {AUDIT}")
        self.assert_refused({f"{STORE}/tests/integration_tests.rs": '#[path = "backfill_audit_log.rs"]\n'
                             'mod backfill_audit_log;\n'}, f"{NAME} is in EXCEPTIONS, but 2 tests")

    def test_a_test_included_from_another_file_type_is_refused(self):
        files = {
            ADDED: '#[path = "fixtures/extra.inc"]\nmod extra;\n',
            f"{STORE}/tests/fixtures/extra.inc": '#[test]\n#[ignore]\nfn should_run() { panic!("missed"); }\n',
        }
        self.assert_refused(files, f"no program compiles {ADDED}")
        files[f"{STORE}/Cargo.toml"] = manifest(*SUITES, "other", "added")
        self.assert_refused(files, "(test added): extra::should_run at crates/store/tests/fixtures/extra.inc")

    def test_every_way_to_ignore_a_test_is_refused(self):
        attributes = {
            "bare": "#[ignore]",
            "space_before_bracket": PENDING.replace('"]', '" ]'),
            "space_after_hash": PENDING.replace("#[", "# [ "),
            "raw_identifier": '#[r#ignore = "slow"]',
            "conditional": '#[cfg_attr(all(), doc = "]", ignore)]',
            "own_approval": '#[ignore = "red, TOG-1; expires 2027-01-31; approved by Sam"]',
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
        self.assert_refused({}, f"(test other): runs at {OTHER}", runs=[["--workspace", "--test", "backfill_audit_log"]])

    def test_a_stale_name_is_refused(self):
        self.assert_refused(self.audit(RUNS), f"{NAME} is in EXCEPTIONS, but 0 tests")
        self.assert_refused(self.audit(LISTED.replace(NAME, "renamed")), f"{NAME} is in EXCEPTIONS", ": renamed at")

    def test_a_wrong_or_missing_tracking_ref_is_refused(self):
        for reason in (*(PENDING.replace("TOG-22948", ref) for ref in ("TOG-22951", "TOG-229480", "no ticket")), "#[ignore]"):
            with self.subTest(reason=reason):
                self.assert_refused(self.audit(LISTED.replace(PENDING, reason)), f"of {NAME} must end with ', TOG-22948;")

    def test_an_exception_cannot_be_extended_or_approved_in_the_source(self):
        for old, new in (("2027-01-31", "2027-02-01"), ("pending", "Sam"), ("pending", "pending ")):
            with self.subTest(new=new):
                self.assert_refused(self.audit(LISTED.replace(old, new)), f"of {NAME} must end with")

    def test_the_exceptions_end_on_their_date(self):
        self.run_ci()
        self.assertEqual(self.check(datetime.date(2027, 1, 31))[0], 0)
        code, output = self.check(datetime.date(2027, 2, 1))
        self.assertEqual(code, 1)
        self.assertIn("had to run in CI by 2027-01-31", output)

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
        self.assert_refused({OTHER: "fn main() {}\n", f"{STORE}/Cargo.toml": manifest(*SUITES)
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


if __name__ == "__main__":
    unittest.main()
