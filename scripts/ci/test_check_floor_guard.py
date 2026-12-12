import importlib.util
import os
import subprocess
import tempfile
import unittest
from datetime import date
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]

SPEC = importlib.util.spec_from_file_location(
    "floor_guard", Path(__file__).with_name("check-floor-guard.py")
)
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)

ESLINT_OFF = "eslint-" + "disable-next-line no-console"
NOQA = "# " + "noqa: F401"
GITLEAKS_ALLOW = "gitleaks:" + "allow"
NOSEMGREP = "nose" + "mgrep"

TODAY = date(2026, 10, 11)
SUPPORT_EXCEPTION = ("crates/*/tests/support/*.rs", "allow(dead_code)", date(2027, 10, 11))
SUPPORT_PATH = "crates/core/tests/support/tracing_capture.rs"

PATCH_ROW = "| Patch coverage | Changed lines >= 80% covered | llvm-cov | every Rust PR |\n"
REAL_PATCH_ROW = "| Patch coverage | Changed lines >= 80% covered | `cargo llvm-cov` + `scripts/ci/check-patch-coverage.py`, `check` lane | every Rust PR |\n"
MOVED_PATCH_ROW = "| Patch coverage | Changed lines >= 80% covered | `cargo llvm-cov --workspace --lib --bins --tests --features two-bot-core/db -- --include-ignored` + `scripts/ci/check-patch-coverage.py`, `rust-tests` lane with disposable Postgres | every Rust PR |\n"
SPLIT_PATCH_ROW = "| Patch coverage | Changed lines >= 80% covered | `cargo llvm-cov --workspace --lib --bins --tests --features two-bot-core/db -- --include-ignored` + `scripts/ci/check-patch-coverage.py`, `patch-coverage` lane with disposable Postgres | every Rust PR |\n"
LINT_ROW = "| Lint | Zero clippy warnings | `cargo clippy --workspace --all-targets -- -D warnings` | every Rust PR |\n"
REAL_LINT_ROW = "| Lint | Zero clippy warnings | `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`, `check` lane | every Rust PR |\n"
REAL_DEPENDENCIES_ROW = "| Dependencies | Nothing at high or above; advisories fail | `cargo-deny check all`, `check` lane | every PR |\n"
REAL_DOCS_ROW = "| Docs build | Zero rustdoc warnings | `cargo doc --workspace --all-features --no-deps --locked` with `RUSTDOCFLAGS: -D warnings`, `check` lane | every Rust PR |\n"
REAL_FORMAT_ROW = "| Format | `cargo fmt --all -- --check` clean | `check` lane | every PR |\n"
REAL_FLOOR_ROW = "| Floor | No waivers, skips, deleted tests, stripped assertions, lowered thresholds; `#[expect(...)]` and `cfg_attr(..., allow/expect/ignore)` count as waivers | `python3 scripts/ci/check-floor-guard.py`, `check` lane | every PR |\n"
FLOOR_RULE_ROW = "| Floor | No waivers, skips, deleted tests, stripped assertions, lowered thresholds | `python3 scripts/ci/check-floor-guard.py` | every PR |\n"
ENFORCED_BASE = (
    "# Constraints\n\n## Enforced with numbers\n\n"
    "| Dimension | Rule | Checked by | Runs at |\n"
    "|-----------|------|-----------|---------|\n"
    + PATCH_ROW
    + LINT_ROW
    + FLOOR_RULE_ROW
)
MEASURED_ROW = "| Project-wide line coverage | 71.3% | must not fall |\n"
EXCEPTION_ROW = (
    "| crates/*/tests/support/*.rs | `allow(dead_code)` | CI maintainers "
    "| 2027-10-11 | shared support |\n"
)
BASE = (
    "# Constraints\n\n## Enforced with numbers\n\n"
    "| Dimension | Rule | Checked by | Runs at |\n"
    "|-----------|------|-----------|---------|\n"
    + PATCH_ROW
    + "\n## Measured, not yet enforced\n\n"
    "| Metric | Today | Direction |\n"
    "|--------|-------|-----------|\n"
    + MEASURED_ROW
    + "\n## Exceptions\n\n"
    "| Path glob | Waiver | Owner | Expires | Why |\n"
    "|-----------|--------|-------|---------|-----|\n"
    + EXCEPTION_ROW
)

def added(path, *lines):
    return [(path, line) for line in lines]

class ScanTests(unittest.TestCase):

    def test_rust_allow_attribute_fails(self):
        errors = gate.scan(
            added("src/handler.rs", "#[allow(dead_code)]", "fn stale() {}"),
            [],
            [],
        )
        self.assertEqual(len(errors), 1)
        self.assertIn("silenced-checker", errors[0])
        self.assertIn("src/handler.rs", errors[0])

    def test_cfg_attr_allow_fails(self):
        errors = gate.scan(
            added("src/handler.rs", "#[cfg_attr(test, allow(dead_code))]"),
            [],
            [],
        )
        self.assertTrue(any("silenced-checker" in e for e in errors), errors)

    def test_added_ignore_attribute_fails(self):
        errors = gate.scan(
            added("crates/core/tests/store.rs", "#[ignore]", "#[test]", "fn it() {}"),
            [],
            [],
        )
        self.assertTrue(any("test-made-easier" in e for e in errors), errors)

    def test_routed_db_ignore_in_integration_target_passes(self):
        errors = gate.scan(
            added(
                "crates/core/tests/store.rs",
                '#[ignore = "requires agent-testdb or CI service"]',
                "fn it() {}",
            ),
            [],
            [],
        )
        self.assertEqual(errors, [])

    def test_routed_db_ignore_outside_any_crate_target_fails(self):
        errors = gate.scan(
            added(
                "tools/harness.rs",
                '#[ignore = "requires agent-testdb or CI service"]',
            ),
            [],
            [],
        )
        self.assertTrue(any("test-made-easier" in e for e in errors), errors)

    def test_deleted_test_file_fails(self):
        errors = gate.scan([], [], ["crates/core/tests/store.rs"])
        self.assertEqual(len(errors), 1)
        self.assertIn("deleted-test", errors[0])

    def test_deleted_constraints_file_fails(self):
        errors = gate.scan([], [], ["CONSTRAINTS.md"])
        self.assertTrue(any("threshold-lowered" in error for error in errors), errors)

    def test_removed_assertion_fails(self):
        errors = gate.scan(
            [],
            [("crates/core/tests/store.rs", "    assert_eq!(got, want);")],
            [],
        )
        self.assertEqual(len(errors), 1)
        self.assertIn("assertion-removed", errors[0])

    def test_deleted_comments_mentioning_assertions_are_not_losses(self):
        for path, line in (
            ("crates/core/tests/store.rs", "    // assert the row survives, it should not move"),
            ("crates/core/src/store_tests.rs", "/// Asserts the cursor should advance."),
            ("crates/core/src/store_tests.rs", "     * assert_eq! is checked below"),
            ("crates/core/tests/fixtures/seed.sql", "-- roundtrip asserts archive coverage"),
            ("scripts/ci/test_thing.py", "    # assertion lives in the helper"),
            ("wrangler/test/job.test.ts", "  // assert.ok is called by the helper"),
        ):
            with self.subTest(path=path):
                self.assertEqual(gate.scan([], [(path, line)], []), [])

    def test_added_comment_does_not_offset_a_dropped_assertion(self):
        errors = gate.scan(
            added("crates/core/tests/store.rs", "// assert_eq!(got, want);"),
            [("crates/core/tests/store.rs", "    assert_eq!(got, want);")],
            [],
        )
        self.assertEqual(len(errors), 1)
        self.assertIn("assertion-removed", errors[0])

    def test_assertion_with_trailing_comment_still_counts(self):
        errors = gate.scan(
            [],
            [("crates/core/tests/store.rs", "    assert!(ok); // keep")],
            [],
        )
        self.assertEqual(len(errors), 1)
        self.assertIn("assertion-removed", errors[0])

    def test_code_after_a_block_comment_still_counts(self):
        for line in (
            "    /* invariant */ assert_eq!(got, want);",
            "     */ assert!(ok);",
            "     * trailing text */ assert!(ok);",
        ):
            with self.subTest(line=line):
                errors = gate.scan([], [("crates/core/tests/store.rs", line)], [])
                self.assertEqual(len(errors), 1, errors)
        self.assertEqual(
            gate.scan(
                added("crates/core/tests/store.rs", "/* invariant */ assert_eq!(got, want);"),
                [("crates/core/tests/store.rs", "assert_eq!(got, want);")],
                [],
            ),
            [],
        )

    def test_comment_prefix_only_counts_for_its_own_language(self):
        for path, line in (
            ("crates/core/tests/store.rs", "-- assert_eq!(got, want);"),
            ("scripts/ci/test_thing.py", "// assert got == want"),
            ("wrangler/test/job.test.ts", "# assert.ok(ready)"),
        ):
            with self.subTest(path=path):
                errors = gate.scan([], [(path, line)], [])
                self.assertEqual(len(errors), 1, errors)

    def test_expired_exception_no_longer_covers_its_waiver(self):
        errors = gate.scan(
            added(SUPPORT_PATH, "#![allow(dead_code)]"),
            [],
            [],
            exceptions=[SUPPORT_EXCEPTION],
            today=date(2027, 10, 12),
        )
        self.assertTrue(any("silenced-checker" in e for e in errors), errors)

    def test_exception_covers_only_its_waiver_text_and_path(self):
        for path, line in (
            (SUPPORT_PATH, "#[allow(deprecated)]"),
            ("crates/core/src/tracing_capture.rs", "#![allow(dead_code)]"),
        ):
            with self.subTest(path=path, line=line):
                errors = gate.scan(
                    added(path, line),
                    [],
                    [],
                    exceptions=[SUPPORT_EXCEPTION],
                    today=TODAY,
                )
                self.assertTrue(any("silenced-checker" in e for e in errors), errors)

    def test_markdown_prose_may_mention_suppressions(self):
        errors = gate.scan(
            added(
                "docs/guide.md",
                "Never add #[allow(dead_code)] or #[ignore] to get green.",
            ),
            [],
            [],
        )
        self.assertEqual(errors, [])

class ThresholdTests(unittest.TestCase):
    def test_lowered_threshold_fails(self):
        errors = gate.threshold_violations(BASE, BASE.replace(">= 80%", ">= 70%"))
        self.assertEqual(len(errors), 1)
        self.assertIn("threshold-lowered", errors[0])

    def test_enforced_row_deleted_with_unrelated_numbered_row_fails(self):
        head = BASE.replace(
            PATCH_ROW,
            "| Docs links | Link-check timeout 90 seconds | `lychee`, `check` lane | every PR |\n",
        )
        errors = gate.threshold_violations(BASE, head)
        self.assertTrue(any("threshold-lowered" in e for e in errors), errors)

    def test_checked_by_replacement_fails(self):
        head = ENFORCED_BASE.replace(
            "`cargo clippy --workspace --all-targets -- -D warnings`", "`true`"
        )
        errors = gate.threshold_violations(ENFORCED_BASE, head)
        self.assertTrue(any("threshold-lowered" in e for e in errors), errors)

    def test_runs_at_real_every_pr_row_cannot_narrow_to_rust_prs(self):
        base = ENFORCED_BASE + REAL_DEPENDENCIES_ROW
        head = base.replace(
            REAL_DEPENDENCIES_ROW,
            REAL_DEPENDENCIES_ROW.replace("every PR", "every Rust PR"),
        )
        errors = gate.threshold_violations(base, head)
        self.assertTrue(any("Runs-at scope narrowed" in e for e in errors), errors)

def git(*args, cwd, env=None):
    subprocess.run(
        ["git", *args],
        cwd=cwd,
        check=True,
        capture_output=True,
        text=True,
        env=env,
    )

def head_sha(root):
    return subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=root, text=True
    ).strip()

def make_repo():
    tmp = tempfile.TemporaryDirectory()
    root = Path(tmp.name)
    environ = {
        "GIT_AUTHOR_NAME": "t",
        "GIT_AUTHOR_EMAIL": "t@t",
        "GIT_COMMITTER_NAME": "t",
        "GIT_COMMITTER_EMAIL": "t@t",
    }
    git("init", "-b", "main", cwd=root)
    git("config", "commit.gpgsign", "false", cwd=root)
    (root / "src").mkdir()
    (root / "src" / "main.rs").write_text("fn main() {}\n")
    git("add", ".", cwd=root)
    git("commit", "-m", "base", cwd=root, env={**os.environ, **environ})
    return tmp, root, {**os.environ, **environ}

class GitPlumbingTests(unittest.TestCase):
    def rename_errors(self, old_path, new_path):
        tmp, root, env = make_repo()
        self.addCleanup(tmp.cleanup)
        source, target = root / old_path, root / new_path
        source.parent.mkdir(parents=True, exist_ok=True)
        source.write_text("#[test]\nfn it_works() { assert_eq!(1, 1); }\n")
        git("add", ".", cwd=root)
        git("commit", "-m", "test fixture", cwd=root, env=env)
        base = head_sha(root)
        target.parent.mkdir(parents=True, exist_ok=True)
        git("mv", old_path, new_path, cwd=root)
        git("commit", "-m", "rename fixture", cwd=root, env=env)
        return gate.check(root, base, head_sha(root))

    def test_copy_status_consumes_both_paths_without_deleting_source(self):
        stream = (
            "C100\0crates/core/tests/test_store.rs\0src/test_store.rs\0"
            "M\0src/main.rs\0D\0crates/core/tests/deleted.rs\0"
            "R100\0crates/core/tests/old.rs\0crates/core/tests/new.rs\0"
        )
        with mock.patch.object(
            gate, "_git", side_effect=[
                subprocess.CompletedProcess([], 0, "", ""),
                subprocess.CompletedProcess([], 0, stream, ""),
                subprocess.CompletedProcess([], 0, "", ""),
            ]
        ):
            added_lines, removed_lines, deleted = gate.collect(ROOT, "base")
        self.assertEqual(added_lines, [])
        self.assertEqual(removed_lines, [])
        self.assertEqual(deleted, ["crates/core/tests/deleted.rs"])

    def test_exception_added_in_the_same_pr_does_not_cover_itself(self):
        tmp, root, env = make_repo()
        try:
            base = head_sha(root)
            git("checkout", "-b", "pr", cwd=root)
            (root / "CONSTRAINTS.md").write_text(BASE)
            (root / "crates" / "core" / "tests" / "support").mkdir(parents=True)
            (root / SUPPORT_PATH).write_text("#![allow(dead_code)]\npub fn helper() {}\n")
            git("add", ".", cwd=root)
            git("commit", "-m", "self-exempting PR", cwd=root, env=env)
            errors = gate.check(root, base, head_sha(root), today=TODAY)
        finally:
            tmp.cleanup()
        self.assertTrue(any("silenced-checker" in e for e in errors), errors)

if __name__ == "__main__":
    unittest.main()
