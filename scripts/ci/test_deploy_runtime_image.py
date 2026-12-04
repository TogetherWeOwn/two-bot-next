from contextlib import chdir
import hashlib
import io
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import Mock, patch
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import deploy_runtime_image as runtime


SHA = "a" * 40
IMAGE = "sha256:" + "b" * 64
RUN = "actions/runs/400"
NAME = "two-bot-runtime-400-2"
ARTIFACT = "actions/artifacts/500"


class RuntimeImageTests(unittest.TestCase):
    def setUp(self):
        context = tempfile.TemporaryDirectory()
        self.addCleanup(context.cleanup)
        self.args = SimpleNamespace(sha=SHA, build_id="700-1", deploy_id="2026.12.04.1+aaaaaaa",
                                    context=Path(context.name) / "image", recovery=False)
        self.blob = self.archive()
        self.meta = {
            "id": 500, "name": NAME, "expired": False, "size_in_bytes": len(self.blob),
            "digest": "sha256:" + hashlib.sha256(self.blob).hexdigest(),
            "workflow_run": {
                "id": 400, "repository_id": runtime.REPOSITORY_ID,
                "head_repository_id": runtime.REPOSITORY_ID,
                "head_branch": "main", "head_sha": SHA,
            },
        }
        self.inventory = [{"id": 500, "name": NAME, "expired": False,
                           "size_in_bytes": self.meta["size_in_bytes"], "digest": self.meta["digest"]}]
        self.current = {"run_attempt": 2, "status": "completed", "conclusion": "success", "head_sha": SHA}
        self.routes = {
            f"{RUN}/artifacts?name={NAME}&per_page=100&page=1":
                {"total_count": 1, "artifacts": self.inventory},
            RUN: self.current, ARTIFACT: self.meta,
        }
        self.api = Mock(side_effect=self.routes.__getitem__)
        self.download = Mock(return_value=self.blob)
        self.docker = Mock(side_effect=[b"", f"{IMAGE} linux/amd64 {SHA}\n".encode(), b""])
        self.evidence = self.enterContext(patch.object(runtime, "workflow_evidence",
                                                       return_value={"run_id": 400, "attempt": 2}))

    def archive(self, *, extra=False):
        blob = io.BytesIO()
        with zipfile.ZipFile(blob, "w") as archive:
            archive.writestr("image-id", IMAGE + "\n")
            archive.writestr("image.tar.gz", b"fixture")
            if extra:
                archive.writestr("../outside", b"unexpected")
        return blob.getvalue()

    def admit(self):
        runtime.load_archive(self.args, self.api, self.download, self.docker)

    def test_main_admits_archive_from_wrangler_directory(self):
        root = self.args.context.parent
        marker = root / runtime.PRODUCER
        marker.parent.mkdir()
        marker.touch()
        wrangler = root / "wrangler"
        wrangler.mkdir()
        subprocess.run(["git", "init", "-q", str(root)], check=True)
        subprocess.run(["git", "add", "--", runtime.PRODUCER], cwd=root, check=True)
        subprocess.run(
            ["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
             "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Fixture"],
            cwd=root, check=True,
        )
        sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=wrangler, text=True).strip()
        with (
            chdir(wrangler),
            patch.dict("os.environ", {"GITHUB_RUN_ID": "700", "GITHUB_RUN_ATTEMPT": "1",
                                      "DEPLOY_ID": f"2026.12.04.1+{sha[:7]}"}),
            patch.object(sys, "argv", ["deploy_runtime_image.py", "--sha", sha,
                                       "--context", str(self.args.context)]),
            patch.object(runtime, "load_archive") as load,
        ):
            self.assertEqual(runtime.main(), 0)
        load.assert_called_once()
        self.assertEqual(load.call_args.args[0].sha, sha)

    def test_build_context_for_the_loaded_digest(self):
        self.admit()
        self.evidence.assert_called_once_with(SHA, self.api, workflow="check.yml",
                                              path=runtime.CHECK_PATH, event="push",
                                              checks=("ci-ok", "container smoke"))
        self.download.assert_called_once_with(ARTIFACT + "/zip")
        self.assertEqual(self.docker.call_args.args,
                         ("image", "tag", IMAGE, "127.0.0.1:1/two-bot-runtime:" + "b" * 64))
        recipe = (self.args.context / "Dockerfile").read_text()
        self.assertIn('com.togetherweown.ci-archive="' + self.meta["digest"] + '"', recipe)
        self.assertIn("COPY --chown=0:0 --chmod=0444 build-identity.json", recipe)

    def test_wrong_archive_digest_refuses_before_docker(self):
        self.download.return_value = b"x" * len(self.blob)
        with self.assertRaisesRegex(runtime.PromotionError, "archive digest mismatch"):
            self.admit()
        self.docker.assert_not_called()

    def test_archive_from_another_head_refuses_before_download(self):
        self.meta["workflow_run"]["head_sha"] = "c" * 40
        with self.assertRaisesRegex(runtime.PromotionError, "run binding mismatch"):
            self.admit()
        self.download.assert_not_called()

    def test_attempt_change_while_downloading_refuses_before_docker(self):
        self.current["run_attempt"] += 1
        with self.assertRaisesRegex(runtime.PromotionError, "attempt changed"):
            self.admit()
        self.docker.assert_not_called()

    def test_unexpected_archive_member_refuses_before_docker(self):
        blob = self.archive(extra=True)
        for record in (self.meta, self.inventory[0]):
            record.update(size_in_bytes=len(blob), digest="sha256:" + hashlib.sha256(blob).hexdigest())
        self.download.return_value = blob
        with self.assertRaisesRegex(runtime.PromotionError, "archive members invalid"):
            self.admit()
        self.docker.assert_not_called()

    def test_loaded_image_digest_must_match_archive_receipt(self):
        self.docker.side_effect = [b"", f"sha256:{'c' * 64} linux/amd64 {SHA}\n".encode()]
        with self.assertRaisesRegex(runtime.PromotionError, "loaded image identity mismatch"):
            self.admit()
        self.assertFalse((self.args.context / "Dockerfile").exists())

    def test_expired_archive_is_only_optional_for_live_recovery(self):
        self.inventory[0]["expired"] = True
        self.meta["expired"] = True
        with self.assertRaisesRegex(runtime.PromotionError, "archive expired"):
            self.admit()
        self.args.recovery = True
        self.admit()
        self.download.assert_not_called()
        self.docker.assert_not_called()

    def test_missing_archive_is_only_optional_for_authorized_recovery(self):
        self.routes[f"{RUN}/artifacts?name={NAME}&per_page=100&page=1"] = {
            "total_count": 0, "artifacts": [],
        }
        with self.assertRaisesRegex(runtime.PromotionError, "archive missing or ambiguous"):
            self.admit()
        self.args.recovery = True
        self.admit()
        self.download.assert_not_called()
        self.docker.assert_not_called()
