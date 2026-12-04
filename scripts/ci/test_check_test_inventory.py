"""Offline tests for the CI test-target inventory HARD gate.

Fixtures build a miniature repo (workflows, one crate, one fuzz target) and
assert the gate passes a routed tree, fails an orphaned target, honours a
reasoned exemption, rejects an empty reason, and fails when the blanket
workspace runs go missing. The real tree is pinned to pass with exactly the
documented exemption.
"""

import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

import importlib.util

SPEC = importlib.util.spec_from_file_location(
    "inventory_gate", Path(__file__).with_name("check-test-inventory.py")
)
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)
PLANNER_SPEC = importlib.util.spec_from_file_location(
    "planner", Path(__file__).with_name("plan-coverage-shards.py"))
PLANNER = importlib.util.module_from_spec(PLANNER_SPEC)
PLANNER_SPEC.loader.exec_module(PLANNER)
COMMAND = next(leg["command"] for leg in PLANNER.FULL_LEGS if leg["id"] == "sweep-ignored")
SWEEP = 'test_run "$COV" ' + COMMAND.removeprefix("cargo ")
SKIPS = COMMAND.split(" --skip ")[1:]


CHECK_YML = """jobs:
  check:
    steps:
      - run: cargo test --workspace --lib --bins --locked
      - run: cargo test --workspace --doc --locked
      - run: cargo clippy --workspace --all-targets --locked
      - run: cargo test --workspace --test '*' --locked
      - run: cargo test -p my-crate --test db_store --locked -- --ignored
      - run: cargo +nightly-2026-10-01 fuzz build
"""

NIGHTLY_YML = """jobs:
  sweep:
    steps:
      - run: cargo test --workspace --locked
"""


def make_root(files):
    tmp = tempfile.TemporaryDirectory()
    root = Path(tmp.name)
    for path, content in files.items():
        full = root / path
        full.parent.mkdir(parents=True, exist_ok=True)
        full.write_text(content)
    return tmp, root


def base_files():
    return {
        ".github/workflows/check.yml": CHECK_YML,
        ".github/workflows/nightly.yml": NIGHTLY_YML,
        "fuzz/Cargo.toml": '[[bin]]\nname = "wiggle"\npath = "fuzz_targets/wiggle.rs"\n',
        "fuzz/fuzz_targets/wiggle.rs": "// target\n",
        "crates/my-crate/Cargo.toml": '[package]\nname = "my-crate"\n',
        "crates/my-crate/tests/plain.rs": "#[test]\nfn it() {}\n",
        "crates/my-crate/tests/db_store.rs": "#[ignore]\n#[test]\nfn it() {}\n",
    }


class FixtureTests(unittest.TestCase):
    def test_routed_tree_passes(self):
        tmp, root = make_root(base_files())
        try:
            self.assertEqual(gate.check(root), [])
        finally:
            tmp.cleanup()

    def test_ignored_target_without_a_step_is_an_orphan(self):
        files = base_files()
        files["crates/my-crate/tests/db_store.rs"] = "#[ignore]\n#[test]\nfn it() {}\n"
        files[".github/workflows/check.yml"] = CHECK_YML.replace(
            "cargo test -p my-crate --test db_store --locked -- --ignored", "true")
        tmp, root = make_root(files)
        try:
            errors = gate.check(root)
        finally:
            tmp.cleanup()
        self.assertEqual(len(errors), 1)
        self.assertIn("db_store", errors[0])

    def test_block_run_followed_by_name_key_does_not_cover(self):
        files = base_files()
        files[".github/workflows/check.yml"] = CHECK_YML.replace(
            "- run: cargo test -p my-crate --test db_store --locked -- --ignored",
            "- run: |\n"
            "          true\n"
            "        name: cargo test -p my-crate --test db_store --locked -- --ignored")
        tmp, root = make_root(files)
        try:
            errors = gate.check(root)
        finally:
            tmp.cleanup()
        self.assertTrue(any("db_store" in error for error in errors),
                        f"name key after a block run must not cover: {errors}")

    def test_block_run_followed_by_env_key_does_not_cover(self):
        files = base_files()
        files[".github/workflows/check.yml"] = CHECK_YML.replace(
            "- run: cargo test -p my-crate --test db_store --locked -- --ignored",
            "- run: |\n"
            "          true\n"
            "        env:\n"
            "          CMD: cargo test -p my-crate --test db_store --locked -- --ignored")
        tmp, root = make_root(files)
        try:
            errors = gate.check(root)
        finally:
            tmp.cleanup()
        self.assertTrue(any("db_store" in error for error in errors),
                        f"env key after a block run must not cover: {errors}")

    def test_block_run_with_command_inside_covers(self):
        files = base_files()
        files[".github/workflows/check.yml"] = CHECK_YML.replace(
            "- run: cargo test -p my-crate --test db_store --locked -- --ignored",
            "- run: |\n"
            "          cargo test -p my-crate --test db_store --locked -- --ignored\n"
            "        name: ignored db_store lane")
        tmp, root = make_root(files)
        try:
            self.assertEqual(gate.check(root), [])
        finally:
            tmp.cleanup()

    def test_skip_only_reference_does_not_cover(self):
        files = base_files()
        files[".github/workflows/nightly.yml"] = (
            NIGHTLY_YML + "      - run: cargo test --workspace --locked -- --skip db_store\n")
        files[".github/workflows/check.yml"] = CHECK_YML.replace(
            "cargo test -p my-crate --test db_store --locked -- --ignored", "true")
        tmp, root = make_root(files)
        try:
            errors = gate.check(root)
        finally:
            tmp.cleanup()
        self.assertTrue(any("db_store" in error for error in errors),
                        f"skip-only reference must not cover: {errors}")

    def test_unignored_target_rides_the_blanket_run(self):
        files = base_files()
        tmp, root = make_root(files)
        try:
            self.assertEqual(gate.check(root), [])
        finally:
            tmp.cleanup()

    def test_blanket_run_removal_orphans_plain_targets(self):
        files = base_files()
        files[".github/workflows/check.yml"] = CHECK_YML.replace("--test '*'", "--test nothing")
        tmp, root = make_root(files)
        try:
            errors = gate.check(root)
        finally:
            tmp.cleanup()
        self.assertTrue(any("plain" in error for error in errors), errors)

    def test_consolidated_inventory_requires_every_module_to_be_registered(self):
        files = base_files()
        tests = "crates/my-crate/tests/"
        registry = tests + "integration_tests.rs"
        files["crates/my-crate/Cargo.toml"] += (
            'autotests = false\n'
            '[[test]]\nname = "it"\npath = "tests/it/main.rs"\n'
            '[[test]]\nname = "db_store"\npath = "tests/db_store.rs"\n'
        )
        files[tests + "it/main.rs"] = '#[path = "../integration_tests.rs"]\nmod suites;\n'
        files[registry] = "mod plain;\n"
        for declarations, extra_file, expected in (
            ("mod plain;\n", None, []),
            ("", None, ["unregistered=['plain']"]),
            ("mod plain;\nmod missing;\n", None, ["missing=['missing']"]),
            ("mod plain;\nmod db_store;\n", None, ["must be disjoint"]),
            ("mod plain;\n", "extra/main.rs", ["unregistered folder-style integration target"]),
        ):
            with self.subTest(declarations=declarations, extra_file=extra_file):
                files[registry] = declarations
                if extra_file:
                    files[tests + extra_file] = "#[test]\nfn it() {}\n"
                tmp, root = make_root(files)
                try:
                    errors = gate.check(root)
                    self.assertEqual(len(errors), len(expected), errors)
                    for message in expected:
                        self.assertIn(message, errors[0])
                finally:
                    tmp.cleanup()

    def test_consolidated_inventory_allows_a_local_common_fixture(self):
        files = base_files()
        tests = "crates/my-crate/tests/"
        files["crates/my-crate/Cargo.toml"] += (
            'autotests = false\n'
            '[[test]]\nname = "it"\npath = "tests/it/main.rs"\n'
            '[[test]]\nname = "db_store"\npath = "tests/db_store.rs"\n'
        )
        files[tests + "it/main.rs"] = (
            '#[cfg(feature = "db")]\n#[path = "../common/mod.rs"]\npub mod common;\n\n'
            '#[path = "../integration_tests.rs"]\nmod suites;\n'
        )
        files[tests + "integration_tests.rs"] = "mod plain;\n"
        for with_fixture in (False, True):
            with self.subTest(with_fixture=with_fixture):
                if with_fixture:
                    files[tests + "common/mod.rs"] = ""
                tmp, root = make_root(files)
                try:
                    errors = gate.check(root)
                    if with_fixture:
                        self.assertEqual(errors, [])
                    else:
                        self.assertTrue(any("must load the suite registry" in error for error in errors))
                finally:
                    tmp.cleanup()

    def test_missing_fuzz_source_is_an_orphan(self):
        files = base_files()
        del files["fuzz/fuzz_targets/wiggle.rs"]
        tmp, root = make_root(files)
        try:
            errors = gate.check(root)
        finally:
            tmp.cleanup()
        self.assertTrue(any("wiggle" in error for error in errors), errors)

    def test_missing_fuzz_build_step_fails(self):
        files = base_files()
        files[".github/workflows/check.yml"] = CHECK_YML.replace(
            "cargo +nightly-2026-10-01 fuzz build", "true")
        tmp, root = make_root(files)
        try:
            errors = gate.check(root)
        finally:
            tmp.cleanup()
        self.assertTrue(any("fuzz" in error for error in errors), errors)

    def test_reasoned_exemption_passes(self):
        files = base_files()
        files["crates/my-crate/tests/db_store.rs"] = "#[ignore]\n#[test]\nfn it() {}\n"
        files[".github/workflows/check.yml"] = CHECK_YML.replace(
            "cargo test -p my-crate --test db_store --locked -- --ignored", "true")
        real_exempt = gate.EXEMPT
        gate.EXEMPT = {**real_exempt, "db_store": "fixture reason"}
        try:
            tmp, root = make_root(files)
            try:
                errors = gate.check(root)
            finally:
                tmp.cleanup()
        finally:
            gate.EXEMPT = real_exempt
        self.assertEqual(errors, [])

    def test_empty_exemption_reason_fails(self):
        real_exempt = gate.EXEMPT
        gate.EXEMPT = {"plain": "  "}
        try:
            tmp, root = make_root(base_files())
            try:
                errors = gate.check(root)
            finally:
                tmp.cleanup()
        finally:
            gate.EXEMPT = real_exempt
        self.assertTrue(any("plain" in error for error in errors), errors)

    def sweep_errors(self, line=None, source="#[ignore]\n#[test]\nfn db_round_trip() {}\n", run=None,
                     head=None, manifest=""):
        files = base_files()
        files["crates/my-crate/tests/db_store.rs"] = source
        files["crates/my-crate/Cargo.toml"] += manifest
        run = run or "if selected sweep-ignored; then\n{}\nfi".format(line or SWEEP)
        body = "".join(f"          {row}\n" for row in run.splitlines())
        files[".github/workflows/check.yml"] = CHECK_YML.replace(
            "cargo test -p my-crate --test db_store --locked -- --ignored", "true") + (
            "  coverage-shard:\n    steps:\n" + gate.LEGS_STEP + (head or gate.LEGS_IF) + "        run: |\n" + body)
        tmp, root = make_root(files)
        try:
            return gate.check(root)
        finally:
            tmp.cleanup()

    def test_sweep_credit_needs_the_exact_reachable_gating_line(self):
        self.assertTrue(gate.SWEEP_RE.fullmatch(COMMAND))
        for narrowed in (COMMAND + " voice", COMMAND.replace("--workspace", "--workspace --exclude x"),
                         COMMAND.replace("--ignored", "--ignored --list")):
            self.assertIsNone(gate.SWEEP_RE.fullmatch(narrowed), narrowed)
        self.assertEqual(self.sweep_errors(), [])
        block = "if selected sweep-ignored; then\n" + SWEEP + "\nfi"
        for case in (
            {"line": SWEEP + " || true"}, {"line": "false && " + SWEEP}, {"line": "echo " + SWEEP},
            {"line": SWEEP + " --skip ''"}, {"line": SWEEP + " --skip db_round"},
            {"line": SWEEP.replace("test_run", "cov_run").replace("--no-fail-fast", "--ignore-run-fail")},
            {"run": "if false; then\n" + block + "\nfi"}, {"run": "cat <<'SH'\n" + block + "\nSH"},
            {"run": "exit 0\n" + block}, {"run": "unused() {\n" + block + "\n}"},
            {"run": 'echo "setup done"\nif false; then\n' + block + "\nfi"},
            {"head": "        if: false\n"}, {"head": gate.LEGS_IF + "        continue-on-error: true\n"},
            {"manifest": '[[test]]\nname = "db_store"\nrequired-features = ["x"]\n'},
            {"manifest": "autotests = false\n"}, {"manifest": '[[ "test" ]]\nname = "db_store"\ntest = false\n'},
            {"source": '#![cfg(feature = "extra")]\n#[ignore]\n#[test]\nfn kept() {}\n'},
            {"source": "#![cfg(all(\n    not(coverage)))]\n#[ignore]\n#[test]\nfn kept() {}\n"},
            {"source": "/* /* */\n#[ignore]\n#[test]\nfn kept() {}\n*/\n"},
            {"source": f"#[ignore]\n#[test]\nfn {SKIPS[1]}() {{}}\n"},
            {"source": "#[ignore]\nconst NOT_A_TEST: u8 = 0;\n"},
        ):
            with self.subTest(case=case):
                self.assertTrue(any("db_store" in error for error in self.sweep_errors(**case)))
        two = '#![cfg(feature = "db")]\n#[ignore = "needs [db]"]\n#[tokio::test]\n// x\nasync fn kept() {}\n'
        self.assertEqual(self.sweep_errors(source=two), [])


class RealTreeTests(unittest.TestCase):
    def test_real_tree_passes_with_the_documented_exemption(self):
        self.assertEqual(gate.check(ROOT), [])
        self.assertEqual(set(gate.EXEMPT), {"reference_docs"})


if __name__ == "__main__":
    unittest.main()
