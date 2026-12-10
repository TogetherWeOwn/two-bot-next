#!/usr/bin/env python3
"""Offline tests for scripts/vendor_brand_tokens.py (no network, no real writes)."""

import contextlib
import importlib.util
import io
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[1] / "vendor_brand_tokens.py"
spec = importlib.util.spec_from_file_location("vendor_brand_tokens", SCRIPT)
vbt = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vbt)

REAL_BRAND = vbt.BRAND_RS
REAL_TOKENS = vbt.TOKENS_RS

TOKENS = (
    b"//! DO NOT EDIT: generated fixture.\n\n"
    b"pub const BRAND_PAGE: u32 = 0x15100F;\n"
    b"pub const BRAND_ACCENT: u32 = 0xFF9C36;\n"
)
NEW_TOKENS = TOKENS + b"pub const BRAND_COLOR_OK: u32 = 0x5FD39A;\n"

def brand_source(tag: str, digest: int) -> str:
    return (
        f'pub const BRAND_KIT_TAG: &str = "{tag}";\n'
        f"pub const BRAND_TOKENS_FNV1A64: u64 = 0x{digest:016X};\n"
    )

class VendorBrandTokensTest(unittest.TestCase):
    def setUp(self):
        base = os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR") or None
        tmp = tempfile.TemporaryDirectory(dir=base)
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.brand = self.dir / "brand.rs"
        self.tokens = self.dir / "brand_tokens.rs"
        self.tokens.write_bytes(TOKENS)
        self.brand.write_text(brand_source("v0.2.0", vbt.fnv1a64(TOKENS)), encoding="utf-8")
        for name, path in (
            ("ROOT", self.dir),
            ("BRAND_RS", self.brand),
            ("TOKENS_RS", self.tokens),
        ):
            patcher = mock.patch.object(vbt, name, path)
            patcher.start()
            self.addCleanup(patcher.stop)
        # Any network use must be explicit; fail loudly otherwise.
        patcher = mock.patch.object(
            vbt.urllib.request, "urlopen", side_effect=AssertionError("network used")
        )
        patcher.start()
        self.addCleanup(patcher.stop)

    def run_main(self, *argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = vbt.main(list(argv))
            except SystemExit as exc:
                code = exc.code
        return code, out.getvalue(), err.getvalue()

    def test_fixture_check_succeeds(self):
        code, out, _ = self.run_main("--check")
        self.assertEqual(code, 0)
        self.assertIn("v0.2.0", out)

if __name__ == "__main__":
    unittest.main()
