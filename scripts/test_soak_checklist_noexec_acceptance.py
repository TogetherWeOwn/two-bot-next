"""Protected acceptance tests: reject soak commands that execute no selected tests.

Acceptance-owned: preserve this file in the combined implementation change;
return suspected test defects to its author, rather than weakening assertions.
This file is intentionally RED until the implementation satisfies the contract.

Contract (offline, stdlib only, no Cargo, subprocesses or network):

* Refuse Cargo ``--no-run`` and libtest ``--list`` as automated soak coverage.
  The validator uses an explicit bounded supported-option vocabulary and
  enforces value arity, including after ``--``.
* Enforce Cargo's single pre-separator filter: at most one positional
  test-name filter may appear before ``--`` (pinned Cargo 1.98.1 rejects a
  second with unexpected-argument and runs nothing); additional filters
  belong after ``--`` where libtest accepts several. A second
  pre-separator filter fails with ``UNSUPPORTED``.
* Compute nonempty effective selected tests after positive filters, ``--exact``,
  ``--skip`` and ignore-mode filtering. Default excludes ``#[ignore]`` tests,
  ``--ignored`` selects only ignored tests, ``--include-ignored`` selects all
  matched tests; the scanner preserves ignored identity across inline and
  external modules. A selected test that is entirely skipped or excluded by
  its ignore mode cannot satisfy coverage; a supported skip leaving real
  executable tests passes. Fail closed for unsupported semantics (misplaced
  known options, excess pre-separator filters).
* Unknown flags and missing/invalid option values fail with stable row-scoped
  reason codes and a next action, without invoking Cargo, subprocesses or
  network.
* Keep the checklist and this validator as the single source of truth. The
  validator documents compact supported-command examples where agents look
  and an offline regression command. Valid existing rows keep resolving, and
  static executable selection stays distinct from actual run evidence.

Reason codes (stable, uppercase tokens in the message):

* ``NOEXEC``: Cargo ``--no-run``, libtest ``--list`` and other non-executing
  modes used as automated coverage.
* ``EMPTY_SELECTION``: no effective tests remain after positive filters,
  ``--exact``, ``--skip`` and ignore-mode filtering (default excludes
  ``#[ignore]``, ``--ignored`` selects only ignored, ``--include-ignored``
  selects all matched).
* ``UNKNOWN_OPTION``: a flag outside the bounded supported vocabulary.
* ``MISSING_VALUE``: a value option with no value token (``--skip`` or
  ``--test-threads`` at the end, ``--test`` or ``-p`` without a value).
* ``INVALID_VALUE``: a value option with an empty or malformed value
  (``--test-threads`` not a positive integer, ``--skip=`` empty, or a flag
  given ``=value`` such as ``--exact=foo``, ``--ignored=foo``, ``--lib=foo``).
* ``UNSUPPORTED``: a known option in the wrong position (libtest ``--skip`` /
  ``--exact`` / ``--ignored`` before ``--``; Cargo ``-p`` / ``--test`` /
  ``--features`` after ``--``) or a second positional test-name filter
  before ``--`` (Cargo accepts at most one; pass the rest after ``--``).

Every new failure message is row-scoped (starts with ``"<entry_id>: "``),
contains its reason code verbatim, and contains a next action (the message,
lowercased, contains ``"next:"`` followed by guidance). The same invalid
command always produces the same message.

Isolation: every ``check_verification`` call in this file runs with
``subprocess``, ``os.system``/``os.popen`` and ``socket`` blocked. A fix that
shells out to Cargo (for example ``cargo test --list``) to compute selection
fails these tests. No fixture invokes Cargo, the network or a database.

Run: PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_soak_checklist_noexec_acceptance.py' -v
"""

import copy
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_soak_checklist as checker
from check_soak_checklist import check_verification, render, validate

ROOT = Path(__file__).resolve().parents[1]
WRAPPED = "python3 scripts/cargo_cache.py run -- test "

# Fixture libtest names: tests::alpha_test, tests::beta_test,
# tests::gamma_other (nonignored inline); tests::quarantined_inline
# (ignored inline); outer::quarantined_outer_test (ignored external via
# `mod outer;`); smoke_case (nonignored integration);
# quarantined_smoke (ignored integration). Ignored names avoid the
# alpha/beta/gamma/smoke substrings used by the nonignored controls, and
# the external ignored name keeps a "test" substring so the whole-target
# `--skip test` control still skips every lib test.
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
        mod outer;
        #[cfg(test)]
        mod tests {
            #[test]
            fn alpha_test() {}
            #[test]
            fn beta_test() {}
            #[test]
            fn gamma_other() {}
            #[ignore]
            #[test]
            fn quarantined_inline() {}
        }
    """,
    "crates/demo/src/outer.rs": """
        #[ignore]
        #[test]
        fn quarantined_outer_test() {}
    """,
    "crates/demo/tests/smoke.rs": """
        #[test] fn smoke_case() {}
        #[ignore]
        #[test] fn quarantined_smoke() {}
    """,
}

# Every subprocess / shell / network entry the validator must never touch.
# The implementation computes selection from source text only.
BLOCKED_CALLS = (
    "subprocess.run",
    "subprocess.Popen",
    "subprocess.call",
    "subprocess.check_output",
    "subprocess.check_call",
    "os.system",
    "os.popen",
    "os.spawnl",
    "os.spawnlp",
    "os.execv",
    "os.execvp",
    "socket.socket",
    "socket.create_connection",
)

def blocked_call(*args, **kwargs):
    raise AssertionError("validator must not invoke subprocesses or network")

def checked(command, entry_id="row", root=None):
    """Run check_verification with subprocesses and network blocked."""
    patches = [mock.patch(target, side_effect=blocked_call) for target in BLOCKED_CALLS]
    for entered in patches:
        entered.start()
    try:
        if root is None:
            return check_verification(entry_id, command)
        return check_verification(entry_id, command, root)
    finally:
        for entered in patches:
            entered.stop()

class NoexecAcceptanceBase(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        scratch = (os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR")
                   or os.environ.get("PAPERCLIP_SCRATCH_DIR"))
        cls.fixture = tempfile.TemporaryDirectory(dir=scratch)
        cls.root = Path(cls.fixture.name)
        for name, source in FIXTURE.items():
            (cls.root / name).parent.mkdir(parents=True, exist_ok=True)
            (cls.root / name).write_text(textwrap.dedent(source))
        cls.parity = (ROOT / "docs/parity.md").read_text()
        cls.checklist = json.loads((ROOT / "docs/soak-checklist.json").read_text())

    @classmethod
    def tearDownClass(cls):
        cls.fixture.cleanup()

    def assert_rejects(self, command, code, entry_id="row"):
        with self.assertRaises(ValueError) as caught:
            checked(WRAPPED + command, entry_id, self.root)
        message = str(caught.exception)
        self.assertTrue(
            message.startswith(f"{entry_id}: "),
            f"row-scoped message must start with '{entry_id}: ': {message[:160]}")
        self.assertIn(code, message, f"stable reason code {code} missing: {message[:300]}")
        self.assertIn(
            "next:", message.lower(),
            f"next action ('next: ...') missing: {message[:300]}")
        return message

    def assert_accepts(self, command, entry_id="row"):
        try:
            checked(WRAPPED + command, entry_id, self.root)
        except ValueError as error:
            self.fail(f"valid command must keep resolving: {command} -> {error}")

    def assert_stable(self, command, code, entry_id="row"):
        first = self.assert_rejects(command, code, entry_id)
        second = self.assert_rejects(command, code, entry_id)
        self.assertEqual(first, second, "same invalid command must produce the same message")


class EffectiveSelectionTests(NoexecAcceptanceBase):
    """Effective selection after filters, --exact and --skip must stay nonempty."""

    def test_skip_covering_every_test_without_positive_filters_fails(self):
        # No positive filter selects the whole target; skipping all of it
        # still leaves no executable test behind.
        self.assert_stable("-p demo --lib -- --skip test", "EMPTY_SELECTION")

    def test_supported_skip_leaving_real_tests_passes(self):
        # "test" matches every lib test; default excludes the two ignored and
        # skipping only alpha leaves beta/gamma executable.
        self.assert_accepts("-p demo --lib test -- --skip alpha_test")
        # Cargo accepts at most one filter before --; the two-filter selection
        # with a skip belongs after the separator and still leaves beta.
        self.assert_accepts("-p demo --lib -- alpha_test beta_test --skip alpha")
        # Exact skip that does not exactly match removes nothing.
        self.assert_accepts("-p demo --test smoke smoke_case -- --exact --skip smoke")
        # Skip with a valid thread count still resolves.
        self.assert_accepts("-p demo --lib test -- --skip alpha_test --test-threads=2")

class UnknownOptionTests(NoexecAcceptanceBase):
    """Flags outside the bounded vocabulary fail closed."""

    def test_unknown_cargo_flags_fail(self):
        for command in (
            "-p demo --lib --not-a-cargo-flag alpha",
            "-p demo --lib --unknown=value alpha",
            "-p demo --lib -Z alpha",
        ):
            with self.subTest(command=command):
                self.assert_stable(command, "UNKNOWN_OPTION")


class LibtestOptionArityTests(NoexecAcceptanceBase):
    """Refuse options pinned libtest rejects before executing any tests."""

    # Every filter resolves under either last-wins or union ignore semantics,
    # so EMPTY_SELECTION cannot conceal an accepted invalid option combination.
    CONFLICTING_IGNORE_MODES = (
        "-p demo --lib -- --ignored --include-ignored quarantined_inline",
        "-p demo --lib -- --include-ignored --ignored quarantined_inline",
    )
    REPEATED_EXACT = (
        "-p demo --lib tests::alpha_test -- --exact --exact",
        "-p demo --lib -- --exact tests::alpha_test --exact",
    )
    REPEATED_IGNORED = (
        "-p demo --lib -- --ignored --ignored quarantined_inline",
        "-p demo --lib -- --ignored outer::quarantined_outer_test --ignored",
    )
    REPEATED_INCLUDE_IGNORED = (
        "-p demo --lib -- --include-ignored --include-ignored quarantined_inline",
        "-p demo --lib -- --include-ignored alpha_test --include-ignored",
    )
    REPEATED_TEST_THREADS = (
        "-p demo --lib alpha_test -- --test-threads 1 --test-threads 1",
        "-p demo --lib alpha_test -- --test-threads 1 --test-threads 2",
        "-p demo --lib -- --test-threads=1 alpha_test --test-threads=1",
        "-p demo --lib -- --test-threads=1 alpha_test --test-threads=2",
        "-p demo --test smoke smoke_case -- --test-threads 1 --test-threads=2",
        "-p demo --test smoke -- --test-threads=2 smoke_case --test-threads 1",
    )

class CargoTargetFlagArityTests(NoexecAcceptanceBase):
    """Refuse repeated Cargo target flags pinned Cargo rejects outright."""

    # Pinned Cargo 1.98.1 exits before running any test with "the argument
    # '--lib' cannot be used multiple times" (identical for --tests and
    # --all-targets). The validator must fail closed with UNSUPPORTED rather
    # than union the duplicate selector away.
    REPEATED_LIB = (
        "-p demo --lib --lib alpha_test",
        "-p demo --lib alpha_test --lib",
    )
    REPEATED_TESTS = (
        "-p demo --tests --tests alpha_test",
        "-p demo --tests alpha_test --tests",
    )
    REPEATED_ALL_TARGETS = (
        "-p demo --all-targets --all-targets alpha_test",
        "-p demo --all-targets alpha_test --all-targets",
    )


if __name__ == "__main__":
    unittest.main()
