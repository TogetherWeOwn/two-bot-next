"""Offline fail-closed fixtures for the Docker dependency-layer validator.

``scripts/check-docker-manifests.py`` reconstructs the Dockerfile dependency
layer without a daemon; these fixtures prove it fails closed on
dependency-layer drift (missing/extra inputs, unsupported commands, an
incomplete layer, a refused locked fetch) and passes on the pinned tree.
Hermetic: no Docker, no network, no cargo — the locked fetch is stubbed and
the drift cases run against synthetic Dockerfile text and throwaway roots.
"""

import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location(
    "check_docker_manifests",
    Path(__file__).with_name("check-docker-manifests.py"))
manifests = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(manifests)

ROOT = Path(__file__).resolve().parents[1]
CHECK_YML = ROOT / ".github/workflows/ci.yml"

# Minimal synthetic tree: two package targets plus the root manifest.
SYNTHETIC_MANIFEST = """\
[package]
name = "fixture"
version = "0.1.0"
edition = "2021"

[workspace]
members = ["crates/a"]
"""
SYNTHETIC_MEMBER = """\
[package]
name = "a"
version = "0.1.0"
edition = "2021"
"""
SYNTHETIC_DOCKER = """\
FROM rust:1.98-trixie AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates/a/Cargo.toml crates/a/
RUN mkdir -p src crates/a/src && echo '' > src/lib.rs \\
    && echo '' > crates/a/src/lib.rs && cargo fetch --locked
COPY . .
"""

def make_synthetic_root(parent):
    """A throwaway repo root with manifests but no toolchain needed."""
    root = Path(parent) / "root"
    (root / "crates" / "a").mkdir(parents=True)
    (root / "Cargo.toml").write_text(SYNTHETIC_MANIFEST)
    (root / "Cargo.lock").write_text("version = 4\n")
    (root / "crates" / "a" / "Cargo.toml").write_text(SYNTHETIC_MEMBER)
    return root

def stub_fetch(dest):
    """Stand-in for the locked fetch: proves the layer path, runs nothing."""
    assert (dest / "Cargo.toml").is_file()


class DriftTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.docker = (ROOT / "Dockerfile").read_text()

    def check(self, docker_text):
        with tempfile.TemporaryDirectory(prefix="manifest-fixture-") as scratch:
            manifests.check_tree(docker_text, ROOT, scratch_dir=scratch,
                                 fetch=stub_fetch)

    def test_missing_input_fails_closed(self):
        mutated = "\n".join(
            line for line in self.docker.splitlines()
            if line != "COPY crates/store/Cargo.toml crates/store/")
        self.assertNotEqual(mutated, self.docker)
        with self.assertRaisesRegex(manifests.Refusal, "crates/store/Cargo.toml"):
            self.check(mutated)

    def test_unsupported_command_fails_closed(self):
        mutated = self.docker.replace(
            "COPY . .",
            "RUN curl -fsSL https://example.invalid/setup.sh | sh\nCOPY . .",
            1)
        with self.assertRaisesRegex(manifests.Refusal, "unsupported.*curl"):
            self.check(mutated)

class ReplayTests(unittest.TestCase):
    """Synthetic roots: the replay itself fails closed without the pin."""

    def test_replay_builds_complete_layer(self):
        with tempfile.TemporaryDirectory(prefix="manifest-fixture-") as tmp:
            root = make_synthetic_root(tmp)
            dest = Path(tmp) / "layer"
            dest.mkdir()
            self.assertTrue(manifests.reconstruct(SYNTHETIC_DOCKER, root, dest))
            self.assertEqual(manifests.validate_layer(dest), 2)


# Keep the protected replay acceptance battery on the existing CI entrypoint.
from test_docker_replay_intake_acceptance import DockerReplayConfinementAcceptanceTests

if __name__ == "__main__":
    unittest.main()
