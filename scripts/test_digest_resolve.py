#!/usr/bin/env python3
"""Offline resolver fixtures; never access a live endpoint or real gh."""

import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import MagicMock, patch
import urllib.error

import digest_resolve as resolve

LIVE = "a" * 40
DEPLOYED = "b" * 40
AUTOMATIC = "c" * 40

class DigestResolveTest(unittest.TestCase):
    def ready(self, body, status=200):
        response = MagicMock()
        response.__enter__.return_value.status = status
        response.__enter__.return_value.read.return_value = body
        return response

    def test_readyz_requires_https_origin_without_credentials(self):
        for url in ("http://example.invalid", "", "https:///empty", "https://u:p@example.invalid", "https://example.invalid?q=x", "https://example.invalid#fragment"):
            with self.subTest(url=url), patch.object(resolve.urllib.request, "urlopen") as opened:
                opened.return_value = self.ready(json.dumps({"build_revision": LIVE}).encode())
                self.assertEqual(resolve.live_revision(url), "")
                opened.assert_not_called()

    def recorded(self, ident, sha=DEPLOYED):
        return {"id": ident, "sha": sha, "description": "2026.10.21.1+" + sha[:7]}

if __name__ == "__main__":
    unittest.main()
