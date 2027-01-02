"""Tests for scripts/ci/apt_install.sh retry behavior (#3892)."""

from __future__ import annotations

import os
import stat
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "apt_install.sh"


class AptInstallTests(unittest.TestCase):
    def _run_with_fake_apt(self, fail_install_until: int, fail_exit: int = 100):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            bin_dir = tmp_path / "bin"
            lists_dir = tmp_path / "lists"
            bin_dir.mkdir()
            lists_dir.mkdir()
            (lists_dir / "stale.index").write_text("old", encoding="utf-8")
            log_file = tmp_path / "calls.log"
            count_file = tmp_path / "install.count"
            fake_apt = bin_dir / "apt-get"
            fake_apt.write_text(
                textwrap.dedent(
                    f"""\
                    #!/usr/bin/env bash
                    echo "$*" >> "{log_file}"
                    if [ "$1" = "update" ]; then
                      if [ -n "$(ls -A "{lists_dir}")" ]; then
                        echo "stale lists were not cleared" >&2
                        exit 99
                      fi
                      echo "fresh" > "{lists_dir}/new.index"
                      exit 0
                    fi
                    count=0
                    if [ -f "{count_file}" ]; then
                      count="$(cat "{count_file}")"
                    fi
                    count=$((count + 1))
                    echo "$count" > "{count_file}"
                    if [ "$count" -le {fail_install_until} ]; then
                      echo "E: File has unexpected size (mirror sync in progress?)" >&2
                      exit {fail_exit}
                    fi
                    exit 0
                    """
                ),
                encoding="utf-8",
            )
            fake_apt.chmod(fake_apt.stat().st_mode | stat.S_IEXEC)
            env = os.environ.copy()
            env["PATH"] = f"{bin_dir}:{env['PATH']}"
            env["APT_LISTS_DIR"] = str(lists_dir)
            env["APT_INSTALL_ATTEMPTS"] = "4"
            env["APT_INSTALL_PAUSE_SECONDS"] = "0"
            result = subprocess.run(
                ["bash", str(SCRIPT), "python3", "cmake"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            calls = log_file.read_text(encoding="utf-8").splitlines() if log_file.exists() else []
            return result, calls

    def test_works_the_first_time(self) -> None:
        result, calls = self._run_with_fake_apt(fail_install_until=0)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(calls), 2)
        self.assertTrue(calls[0].startswith("update"))
        self.assertTrue(calls[1].startswith("install"))

    def test_works_the_second_time(self) -> None:
        result, calls = self._run_with_fake_apt(fail_install_until=1)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(calls), 4)
        self.assertEqual(sum(1 for c in calls if c.startswith("update")), 2)
        self.assertEqual(sum(1 for c in calls if c.startswith("install")), 2)

    def test_never_works_returns_apt_error(self) -> None:
        result, calls = self._run_with_fake_apt(fail_install_until=99, fail_exit=100)
        self.assertEqual(result.returncode, 100)
        self.assertIn("unexpected size", result.stderr)
        self.assertEqual(len(calls), 8)


if __name__ == "__main__":
    unittest.main()
