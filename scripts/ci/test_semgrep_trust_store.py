"""Offline trust-anchor regression and CI wiring; no TLS traffic or installs."""

import hashlib
import json
import os
from pathlib import Path
import ssl
import subprocess
import sys
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
FIXTURES = ROOT / "scripts/ci/fixtures"
CHECK = ROOT / "scripts/ci/check-semgrep-trust-store.py"
BAD_SHA256 = "86a1ecba089c4a8d3bbe2734c612ba341d813e043cf9e8a862cd5c57a36bbe6b"
GATE = ROOT / "scripts/ci/semgrep-gate.sh"
LOCK = ROOT / "scripts/ci/semgrep-requirements.txt"
INSTALLER_LOCK = ROOT / "scripts/ci/semgrep-installer-requirements.txt"
CHECK_WORKFLOW = ROOT / ".github/workflows/check.yml"


class SemgrepTrustStoreTests(unittest.TestCase):
    def setUp(self):
        scratch = os.environ.get("PAPERCLIP_SCRATCH_DIR") or os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR")
        self.directory = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.good = (FIXTURES / "isrg-x1.pem").read_text()
        self.bad = (FIXTURES / "emsign-g3.pem").read_text()

    def run_gate(self, contents, expected_status, expected_code, installed=False):
        bundle = self.root / "bundle.pem"
        bundle.write_text(contents)
        env = {"PATH": os.environ["PATH"], "PYTHONDONTWRITEBYTECODE": "1"}
        command = [sys.executable, str(CHECK)]
        if installed:
            # Only certifi.where() is substituted. The real gate and OpenSSL
            # load the fixture; this proves the default installed-bundle path.
            (self.root / "certifi.py").write_text(
                "from pathlib import Path\n"
                "def where():\n"
                "    return str(Path(__file__).with_name('bundle.pem'))\n")
            env["PYTHONPATH"] = str(self.root)
        else:
            command += ["--bundle", str(bundle)]
        result = subprocess.run(command, env=env, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, expected_status, result.stderr + result.stdout)
        report = json.loads(result.stdout)
        self.assertEqual(report["schema"], "semgrep-trust-store.v1")
        self.assertEqual(report["code"], expected_code)
        self.assertFalse(report["retryable"])
        self.assertIn("next_action", report)
        return report

    def test_public_certificate_fixture_identities(self):
        self.assertEqual(hashlib.sha256(ssl.PEM_cert_to_DER_cert(self.bad)).hexdigest(), BAD_SHA256)
        self.assertEqual(hashlib.sha256(ssl.PEM_cert_to_DER_cert(self.good)).hexdigest(),
                         "96bcec06264976f37460779acf28c5a7cfe8a3c0aae11a8ffcee05c0bddf08c6")

    def test_safe_root_passes(self):
        report = self.run_gate(self.good, 0, "trust_store_clean")
        self.assertEqual(report["certificate_count"], 1)
        self.assertEqual(report["blocked_sha256"], [])

    def test_compromised_root_alone_fails(self):
        report = self.run_gate(self.bad, 1, "compromised_trust_anchor")
        self.assertEqual(report["blocked_sha256"], [BAD_SHA256])

    def test_old_bundle_negative_case_rejects_compromised_root_in_either_order(self):
        for contents in (self.good + self.bad, self.bad + self.good):
            with self.subTest(compromised_first=contents.startswith(self.bad)):
                report = self.run_gate(contents, 1, "compromised_trust_anchor")
                self.assertEqual(report["certificate_count"], 2)
                self.assertEqual(report["blocked_sha256"], [BAD_SHA256])

    def test_identity_check_does_not_depend_on_comment_or_pem_wrapping(self):
        body = "".join(self.bad.splitlines()[1:-1])
        rewrapped = "\n".join(body[i:i + 40] for i in range(0, len(body), 40))
        self.run_gate("# harmless-looking label\n-----BEGIN CERTIFICATE-----\n" +
                      rewrapped + "\n-----END CERTIFICATE-----\n", 1, "compromised_trust_anchor")

    def test_empty_and_malformed_bundles_fail_closed(self):
        for contents in ("", "not a PEM bundle", "-----BEGIN CERTIFICATE-----\ninvalid\n-----END CERTIFICATE-----\n"):
            with self.subTest(contents=contents):
                self.run_gate(contents, 2, "trust_store_unavailable")

    def test_default_checks_installed_certifi_bundle(self):
        self.run_gate(self.good, 0, "trust_store_clean", installed=True)
        self.run_gate(self.good + self.bad, 1, "compromised_trust_anchor", installed=True)

    def test_missing_certifi_fails_closed_without_os_store_fallback(self):
        result = subprocess.run([sys.executable, "-S", str(CHECK)],
                                env={"PATH": os.environ["PATH"]},
                                capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(json.loads(result.stdout)["code"], "trust_store_unavailable")

    def test_missing_bundle_fails_closed(self):
        result = subprocess.run([sys.executable, str(CHECK), "--bundle", str(self.root / "missing.pem")],
                                capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(json.loads(result.stdout)["code"], "trust_store_unavailable")

    def test_ci_checks_installed_bundle_before_scanning_without_waivers(self):
        workflow = yaml.load(CHECK_WORKFLOW.read_text(), Loader=yaml.BaseLoader)
        lane = workflow["jobs"]["check"]
        step = next(step for step in lane["steps"] if step.get("name") == "Semgrep Rust rules (HARD)")
        for job_step in lane["steps"]:
            self.assertFalse(job_step.get("uses", "").startswith("docker://semgrep/semgrep"), job_step)
        self.assertNotIn("uses", step)
        self.assertEqual(step["shell"], "bash")
        self.assertNotIn("volumes", lane["container"])
        self.assertNotRegex(step["run"], r"\bdocker\b|docker\.sock")
        self.assertNotRegex(GATE.read_text(), r"\bdocker\b|docker\.sock")
        requirements = [line for line in LOCK.read_text().splitlines() if not line.startswith("#")]
        self.assertEqual(sum(line.startswith("semgrep==1.188.0 ") for line in requirements), 1)
        self.assertEqual(sum(line.startswith("certifi==2026.11.20 ") for line in requirements), 1)
        self.assertEqual(sum(line.startswith("opentelemetry-api==1.45.3 ") for line in requirements), 1)
        self.assertEqual(sum(line.startswith("wcmatch==11.2 ") for line in requirements), 1)
        for requirement in requirements:
            self.assertRegex(requirement, r"^[\w.-]+==[\w.]+ --hash=sha256:[a-f0-9]{64}$")
        installer = [line for line in INSTALLER_LOCK.read_text().splitlines() if not line.startswith("#")]
        self.assertEqual(len(installer), 1)
        self.assertRegex(installer[0], r"^uv==[\d.]+ --hash=sha256:[a-f0-9]{64}$")
        self.assertEqual(step["env"]["SEMGREP_SEND_METRICS"], "off")
        self.assertEqual(step["env"]["SEMGREP_ENABLE_VERSION_CHECK"], "0")
        self.assertLessEqual({"QUALITY_BASE", "QUALITY_HEAD"}, set(step["env"]))
        self.assertNotIn("continue-on-error", step)
        self.assertNotIn("continue-on-error", lane)
        self.assertEqual(step["if"], "needs.job-inputs.outputs.rust != 'false'")
        self.assertIn("check", workflow["jobs"]["ci-ok"]["needs"])
        self.assertTrue(any("scripts/ci/run_unittests_parallel.py -s scripts/ci -p 'test_*.py'" in s.get("run", "")
                            for s in lane["steps"]))

        # The gate checks the virtual environment’s certifi bundle before scanning.
        lines = GATE.read_text().splitlines()
        self.assertIn("set -eu", lines)
        trust = lines.index("python3 scripts/ci/check-semgrep-trust-store.py")
        scan = lines.index("python3 scripts/ci/check-semgrep-warn.py \\")
        self.assertLess(trust, scan)
        self.assertEqual(lines[scan + 1].strip(),
                         '--base-ref "$QUALITY_BASE" --head-ref "$QUALITY_HEAD" --semgrep semgrep')

    def test_native_step_propagates_bootstrap_install_and_scan_failures(self):
        workflow = yaml.load(CHECK_WORKFLOW.read_text(), Loader=yaml.BaseLoader)
        step = next(step for step in workflow["jobs"]["check"]["steps"]
                    if step.get("name") == "Semgrep Rust rules (HARD)")
        calls = self.root / "calls.jsonl"
        python = self.root / "python3"
        python.write_text(
            f"#!{sys.executable}\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "if sys.argv[2] == 'venv':\n"
            "    bin_dir = Path(sys.argv[-1]) / 'bin'\n"
            "    bin_dir.mkdir()\n"
            "    (bin_dir / 'uv').symlink_to(Path(__file__).with_name('uv'))\n"
            "with open(os.environ['CALLS'], 'a') as calls:\n"
            "    print(json.dumps(sys.argv[1:]), file=calls)\n"
            "sys.exit(int(os.environ[sys.argv[2].upper() + '_EXIT']))\n"
        )
        python.chmod(0o755)
        uv = self.root / "uv"
        uv.write_text(
            f"#!{sys.executable}\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "args = sys.argv[1:]\n"
            "override = Path(args[args.index('--overrides') + 1]).read_text()\n"
            "with open(os.environ['CALLS'], 'a') as calls:\n"
            "    print(json.dumps(['uv', *args, override]), file=calls)\n"
            "sys.exit(int(os.environ['UV_EXIT']))\n"
        )
        uv.chmod(0o755)
        gate = self.root / "scripts/ci/semgrep-gate.sh"
        gate.parent.mkdir(parents=True)
        (gate.parent / LOCK.name).write_text(LOCK.read_text())
        gate.write_text(
            "printf '%s\\n' '[\"scan\"]' >> \"$CALLS\"\n"
            'case "$PATH" in "$RUNNER_TEMP"/semgrep.*/bin:*) ;; *) exit 99;; esac\n'
            'exit "$SCAN_EXIT"\n'
        )
        env = {"PATH": f"{self.root}{os.pathsep}{os.defpath}", "RUNNER_TEMP": str(self.root),
               "CALLS": str(calls)}
        for venv, pip, resolver, scan, outcome, expected in (
            (0, 0, 0, 0, 0, ["venv", "pip", "uv", "scan"]),
            (1, 0, 0, 0, 1, ["venv"]),
            (0, 1, 0, 0, 1, ["venv", "pip"]),
            (0, 0, 1, 0, 1, ["venv", "pip", "uv"]),
            (0, 0, 0, 1, 1, ["venv", "pip", "uv", "scan"]),
        ):
            with self.subTest(venv=venv, pip=pip, resolver=resolver, scan=scan):
                calls.write_text("")
                result = subprocess.run(
                    ["bash", "-c", step["run"]], cwd=self.root, capture_output=True, text=True, timeout=10,
                    env={**env, "VENV_EXIT": str(venv), "PIP_EXIT": str(pip),
                         "UV_EXIT": str(resolver), "SCAN_EXIT": str(scan)},
                )
                self.assertEqual(result.returncode, outcome, result.stderr)
                commands = [json.loads(line) for line in calls.read_text().splitlines()]
                self.assertEqual([cmd[1] if cmd[0] == "-m" else cmd[0] for cmd in commands], expected)
                if "pip" in expected:
                    self.assertEqual(commands[1], [
                        "-m", "pip", "--isolated", "--python", commands[0][-1], "install",
                        "--disable-pip-version-check", "--only-binary=:all:", "--require-hashes",
                        "-r", str(INSTALLER_LOCK.relative_to(ROOT)),
                    ])
                if "uv" in expected:
                    scanner = Path(commands[0][-1])
                    wcmatch = next(line for line in LOCK.read_text().splitlines() if line.startswith("wcmatch=="))
                    self.assertEqual(commands[2], [
                        "uv", "--no-config", "pip", "install", "--python", str(scanner / "bin/python"),
                        "--only-binary=:all:", "--require-hashes", "--overrides", str(scanner / "overrides.txt"),
                        "-r", str(LOCK.relative_to(ROOT)), f"{wcmatch}\n",
                    ])
                self.assertFalse(list(self.root.glob("semgrep.*")))

    def test_gate_fails_closed_without_diff_refs(self):
        env = {k: v for k, v in os.environ.items() if k not in ("QUALITY_BASE", "QUALITY_HEAD")}
        for present in ({}, {"QUALITY_BASE": "base"}, {"QUALITY_HEAD": "head"}):
            with self.subTest(present=present):
                result = subprocess.run(["sh", str(GATE)], env={**env, **present},
                                        capture_output=True, text=True, timeout=10)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("is required", result.stderr)


if __name__ == "__main__":
    unittest.main()
