"""Check the Rust scanner's workspace and filesystem boundaries."""

from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from trusted_codeql import require_rust_check, rust_helper_arguments


class TrustedCodeqlTests(unittest.TestCase):
    def test_check_requires_each_locked_workspace(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "source"
            fuzz = source / "fuzz"
            fuzz.mkdir(parents=True)
            (fuzz / "Cargo.lock").touch()
            report = root / "cargo-check-workspaces"
            report.write_text(f"{source}\0")
            with self.assertRaisesRegex(ValueError, "missing: .*fuzz"):
                require_rust_check(root, source)
            report.write_text(f"{source}\0{fuzz}\0")
            require_rust_check(root, source)
            (root / "cargo-check-failed").write_text(f"{fuzz}\0")
            with self.assertRaisesRegex(ValueError, "failed: .*fuzz"):
                require_rust_check(root, source)

    def test_sandbox_excludes_analysis_files(self):
        root = Path("/scan")
        source, scratch, toolchain = (root / name for name in ("source", "cargo", "toolchain"))
        argv = rust_helper_arguments(source, scratch, toolchain, toolchain / "bin/cargo")
        mounted = [argv[index + 1] for index, value in enumerate(argv) if value == "--bind"]
        self.assertEqual(mounted, [scratch])
        self.assertNotIn(root / "rust/database", argv)
        self.assertNotIn(root / "wrappers", argv)
        self.assertIn("--unshare-all", argv)
        self.assertIn("--clearenv", argv)
