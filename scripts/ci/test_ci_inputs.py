import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ".github/actions/ci-inputs/inputs.sh"
WORKFLOW = (ROOT / ".github/workflows/ci.yml").read_text()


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

    def test_a_change_runs_the_jobs_that_read_it(self):
        for path, expected in (
            ("crates/bot/src/main.rs", ("true", "true")),
            ("crates/store/migrations/0001_new.sql", ("true", "true")),
            ("crates/music-worker/src/main.rs", ("true", "false")),
            ("Dockerfile", ("true", "true")),
            (".github/workflows/ci.yml", ("true", "true")),
            ("crates/bot/tests/it/main.rs", ("true", "false")),
            # Rust tests read this page, so a change to it alone can break them.
            ("docs/metrics.md", ("true", "false")),
            ("docs/README.md", ("false", "false")),
            ("a new folder/notes.txt", ("false", "false")),
        ):
            with self.subTest(path):
                self.write(path, "changed\n")
                self.commit()
                self.assertEqual(self.affected(), expected)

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

    def test_files_missing_from_a_list_are_missing_from_its_checkout(self):
        self.write("docs/generated/commands.md")
        self.assertEqual(self.inputs("keep-only", "rust").returncode, 0)
        for path, kept in (("docs/metrics.md", True), ("crates/bot/src/main.rs", True), (SCRIPT, True),
                           ("docs/generated/commands.md", True), ("docs/README.md", False)):
            self.assertEqual((self.repo / path).exists(), kept, path)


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
