import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ".github/actions/ci-inputs/inputs.sh"
WORKFLOW = (ROOT / ".github/workflows/ci.yml").read_text()
# A changed file, then whether the Rust jobs and the image job must run and keep it.
CHANGES = (
    ("crates/bot/src/main.rs", True, True),
    ("crates/bot/tests/it/main.rs", True, False),
    ("crates/store/migrations/0001_new.sql", True, True),
    ("crates/music-worker/src/main.rs", True, False),
    ("crates/music-worker/Cargo.toml", True, True),
    ("Dockerfile", True, True),
    (".github/workflows/ci.yml", True, True),
    ("wrangler/src/worker.ts", True, False),
    # Rust tests read this page, so a change to it alone can break them.
    ("docs/metrics.md", True, False),
    ("docs/README.md", False, False),
    ("scripts/ci/flake_ledger.py", False, False),
    ("wrangler/wrangler.toml", False, False),
    (".github/workflows/release.yml", False, False),
    # Cargo, rustup, rustfmt and clippy find these by their place. Nothing names them, so nothing
    # else fails when they are gone.
    ("tests/root_probe.rs", True, False),
    ("tests/probe/main.rs", True, False),
    ("tests/probe/support.rs", True, False),
    ("tests/probe/data/answer.txt", True, False),
    ("build.rs", True, True),
    ("src/bin/probe.rs", True, True),
    ("examples/probe.rs", True, True),
    ("examples/probe/main.rs", True, True),
    ("benches/probe.rs", True, True),
    ("crates/new/Cargo.toml", True, True),
    ("crates/new/src/lib.rs", True, True),
    (".cargo/config.toml", True, True),
    (".cargo/config", True, True),
    ("rust-toolchain", True, True),
    (".rustfmt.toml", True, True),
    (".clippy.toml", True, True),
    ("wrangler/.npmrc", True, False),
    ("a new folder/a file no list knows é.txt", True, True),
)


class CiInputsTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.repo = Path(folder.name)
        for source in (".github/actions/ci-inputs", ".github/ci-inputs"):
            shutil.copytree(ROOT / source, self.repo / source)
        self.git("init", "--quiet")
        for path in ("docs/metrics.md", "docs/README.md", "crates/bot/src/main.rs", "crates/bot/tests/it/main.rs"):
            self.write(path)
        self.commit()

    def git(self, *arguments):
        return subprocess.run(
            ["git", "-c", "user.name=test", "-c", "user.email=test@example.invalid", *arguments],
            cwd=self.repo, check=True, capture_output=True, text=True).stdout

    def write(self, path, text="made up\n"):
        (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
        (self.repo / path).write_text(text)

    def commit(self):
        self.git("add", "--all")
        self.git("commit", "--quiet", "--message", "change")

    def inputs(self, *arguments):
        return subprocess.run(["bash", SCRIPT, *arguments], cwd=self.repo, capture_output=True, text=True)

    def affected(self):
        return tuple(self.inputs("changed", name, "HEAD^1").stdout.strip() for name in ("rust", "image"))

    def kept(self, path):
        found = []
        for name in ("rust", "image"):
            self.assertEqual(self.inputs("keep-only", name).returncode, 0)
            found.append((self.repo / path).exists())
            self.git("checkout", "--force", "HEAD")
        return tuple(found)

    def test_a_change_runs_the_jobs_that_can_read_it_and_stays_in_their_checkout(self):
        for path, *expected in CHANGES:
            with self.subTest(path):
                self.write(path, "changed\n")
                self.commit()
                self.assertEqual(self.affected(), tuple("true" if job else "false" for job in expected))
                self.assertEqual(self.kept(path), tuple(expected))

    def test_a_push_runs_every_job_with_its_whole_checkout(self):
        self.write("docs/README.md", "changed\n")
        self.commit()
        action = yaml.safe_load((ROOT / ".github/actions/ci-inputs/action.yml").read_text())
        for event, affected in (("pull_request", "false"), ("push", "true")):
            output = self.repo / "output"
            output.write_text("")
            subprocess.run(["bash", "-eo", "pipefail", "-c", action["runs"]["steps"][0]["run"]],
                           cwd=self.repo, check=True, capture_output=True,
                           env={"PATH": "/usr/bin:/bin", "EVENT_NAME": event, "GITHUB_OUTPUT": str(output)})
            self.assertEqual(output.read_text(), f"rust={affected}\nimage={affected}\n", event)
        jobs = yaml.safe_load(WORKFLOW)["jobs"]
        for name in ("rust", "test", "container"):
            narrowing = [step for step in jobs[name]["steps"] if "keep-only" in step.get("run", "")]
            self.assertEqual([step.get("if") for step in narrowing], ["github.event_name == 'pull_request'"], name)

    def test_moving_or_deleting_an_input_counts_as_a_change(self):
        self.git("mv", "crates/bot/src/main.rs", "docs/old-main.rs")
        self.commit()
        self.assertEqual(self.affected(), ("true", "true"))
        self.git("rm", "--quiet", "docs/metrics.md")
        self.commit()
        self.assertEqual(self.affected(), ("true", "false"))

    def test_an_unknown_base_is_an_error_and_not_an_unaffected_job(self):
        result = self.inputs("changed", "rust", "no-such-commit")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")

    def test_files_a_job_made_itself_stay(self):
        self.write("docs/generated/commands.md")
        self.assertEqual(self.inputs("keep-only", "rust").returncode, 0)
        self.assertTrue((self.repo / "docs/generated/commands.md").exists())
        self.assertFalse((self.repo / "docs/README.md").exists())


class CheckTests(unittest.TestCase):
    def accepts(self, results, rust="true", image="true"):
        script = WORKFLOW[WORKFLOW.index("- name: Require every job to pass"):].split("run: |\n", 1)[1]
        jobs = re.search(r"needs:\s*\[([^\]]*)\]", WORKFLOW[WORKFLOW.index("\n  check:\n"):]).group(1)
        needs = {name.strip(): {"result": "success", "outputs": {}} for name in jobs.split(",") if name.strip()}
        needs["changes"]["outputs"] = {"rust": rust, "image": image}
        for name, result in results.items():
            self.assertIn(name, needs)
            needs[name]["result"] = result
        return subprocess.run(["bash", "-e", "-c", script], capture_output=True, env={
            "PATH": "/usr/bin:/bin", "RESULTS": json.dumps(needs)}).returncode == 0

    def test_only_a_job_the_change_cannot_affect_may_be_skipped(self):
        self.assertTrue(self.accepts({}))
        self.assertTrue(self.accepts({"rust": "skipped", "test": "skipped"}, rust="false"))
        self.assertTrue(self.accepts({"container": "skipped"}, image="false"))
        self.assertFalse(self.accepts({"test": "skipped"}))
        self.assertFalse(self.accepts({"test": "skipped"}, rust=""))
        self.assertFalse(self.accepts({"container": "skipped"}, rust="false"))
        for name in ("lint", "worker", "migration"):
            self.assertFalse(self.accepts({name: "skipped"}, rust="false", image="false"), name)

    def test_any_other_result_fails(self):
        for name in ("changes", "lint", "rust", "test", "worker", "container", "migration"):
            for result in ("failure", "cancelled"):
                self.assertFalse(self.accepts({name: result}, rust="false", image="false"), (name, result))


if __name__ == "__main__":
    unittest.main()
