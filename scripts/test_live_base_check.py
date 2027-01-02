"""Unit tests for scripts/live_base_check.py."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import urllib.request

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))
import live_base_check as lbc

ACCOUNT = "a" * 32
TOKEN = "t" * 32
WORKER = "two-bot-next-production"
VERSION_ID = "d079dc2a-b659-43bc-a4ee-4b4934f34dbc"
SHA_A = "17741dc0b51c4163811f27f8d2cc01fa9af60c50"
SHA_B = "2222222222222222222222222222222222222222"


def cf_response(result: object, *, success: bool = True, status: int = 200) -> tuple[int, bytes]:
    return status, json.dumps({"success": success, "errors": [], "result": result}).encode("utf-8")


def fake_fetch(
    *,
    deployments: object | None = None,
    version: object | None = None,
    deployments_status: int = 200,
    version_status: int = 200,
) -> lbc.HttpFetch:
    def fetch(request: urllib.request.Request, _timeout: int) -> tuple[int, bytes]:
        assert request.get_header("Authorization") == f"Bearer {TOKEN}"
        assert request.get_header("User-agent") == lbc.USER_AGENT
        if request.full_url.endswith(f"/workers/scripts/{WORKER}/deployments"):
            if deployments is None:
                entry: dict[str, object] = {"version_id": VERSION_ID, "percentage": 100}
                return cf_response({"deployments": [{"versions": [entry]}]}, status=deployments_status)
            return cf_response(deployments, status=deployments_status)
        if request.full_url.endswith(f"/workers/scripts/{WORKER}/versions/{VERSION_ID}"):
            if version is None:
                return cf_response({"id": VERSION_ID}, status=version_status)
            return cf_response(version, status=version_status)
        raise AssertionError(f"unexpected URL: {request.full_url}")

    return fetch


def head_sha() -> str:
    return subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=SCRIPTS.parent,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()


class LiveBaseCheckTest(unittest.TestCase):
    def test_resolves_sha_from_annotations_and_bindings(self) -> None:
        cases: dict[str, dict[str, object]] = {
            "workers/tag": {"id": VERSION_ID, "annotations": {"workers/tag": SHA_A, "workers/message": "manual note"}},
            "workers/message": {"id": VERSION_ID, "annotations": {"workers/message": SHA_A}},
            "metadata.tag": {"id": VERSION_ID, "metadata": {"tag": SHA_A}},
            "metadata.message": {"id": VERSION_ID, "metadata": {"message": SHA_A}},
            "RELEASE_SHA binding": {
                "id": VERSION_ID,
                "resources": {"bindings": [{"name": "RELEASE_SHA", "type": "plain_text", "text": SHA_A}]},
            },
            "agreeing markers": {
                "id": VERSION_ID,
                "annotations": {"workers/tag": SHA_A, "workers/message": SHA_A},
                "resources": {"bindings": [{"name": "RELEASE_SHA", "type": "plain_text", "text": SHA_A}]},
            },
        }
        for name, version in cases.items():
            with self.subTest(name):
                resolved = lbc.resolve_base_sha(ACCOUNT, TOKEN, WORKER, {}, fetch=fake_fetch(version=version))
                self.assertEqual(resolved, (VERSION_ID, SHA_A))

    def test_known_fallback_when_version_is_unstamped(self) -> None:
        resolved = lbc.resolve_base_sha(
            ACCOUNT,
            TOKEN,
            WORKER,
            {VERSION_ID: SHA_A},
            fetch=fake_fetch(version={"id": VERSION_ID, "annotations": {"workers/message": "legacy"}}),
        )
        self.assertEqual(resolved, (VERSION_ID, SHA_A))

    def test_fails_closed_on_missing_unknown_or_conflicting_version(self) -> None:
        empty_deployments: dict[str, object] = {"deployments": []}
        split_deployments: dict[str, object] = {
            "deployments": [
                {
                    "versions": [
                        {"version_id": VERSION_ID, "percentage": 50},
                        {"version_id": "11111111-1111-4111-8111-111111111111", "percentage": 50},
                    ]
                }
            ]
        }
        partial_deployments: dict[str, object] = {
            "deployments": [{"versions": [{"version_id": VERSION_ID, "percentage": 90}]}]
        }
        invalid_id_deployments: dict[str, object] = {
            "deployments": [{"versions": [{"version_id": "not-a-uuid", "percentage": 100}]}]
        }
        cases: dict[str, tuple[lbc.HttpFetch, dict[str, str]]] = {
            "no deployments": (fake_fetch(deployments=empty_deployments), {}),
            "split traffic": (fake_fetch(deployments=split_deployments), {}),
            "partial traffic": (fake_fetch(deployments=partial_deployments), {}),
            "invalid version id": (fake_fetch(deployments=invalid_id_deployments), {}),
            "unknown version without marker": (fake_fetch(version={"id": VERSION_ID}), {}),
            "different known version": (
                fake_fetch(version={"id": VERSION_ID}),
                {"11111111-1111-4111-8111-111111111111": SHA_A},
            ),
            "invalid sha in annotation": (
                fake_fetch(version={"id": VERSION_ID, "annotations": {"workers/tag": "not-a-sha"}}),
                {},
            ),
            "conflicting version markers": (
                fake_fetch(version={"id": VERSION_ID, "annotations": {"workers/tag": SHA_A, "workers/message": SHA_B}}),
                {},
            ),
            "known disagrees with api marker": (
                fake_fetch(version={"id": VERSION_ID, "annotations": {"workers/tag": SHA_A}}),
                {VERSION_ID: SHA_B},
            ),
            "version id drift": (
                fake_fetch(version={"id": "11111111-1111-4111-8111-111111111111", "annotations": {"workers/tag": SHA_A}}),
                {},
            ),
            "http 401": (fake_fetch(deployments_status=401), {VERSION_ID: SHA_A}),
        }
        for name, (fetch, known) in cases.items():
            with self.subTest(name):
                with self.assertRaises(lbc.LiveBaseError):
                    lbc.resolve_base_sha(ACCOUNT, TOKEN, WORKER, known, fetch=fetch)

    def test_verify_commit_rejects_invalid_and_missing_sha(self) -> None:
        with self.assertRaises(lbc.LiveBaseError):
            lbc.verify_commit_exists("not-a-sha")
        with self.assertRaises(lbc.LiveBaseError):
            lbc.verify_commit_exists("0" * 40, cwd=SCRIPTS.parent)
        lbc.verify_commit_exists(head_sha(), cwd=SCRIPTS.parent)

    def test_validate_pg_ledger_checks_files_and_checksums(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            mig = root / "migrations"
            mig.mkdir()
            sql_a = mig / "0001_init.sql"
            sql_b = mig / "0002_add.sql"
            sql_a.write_bytes(b"CREATE TABLE t (id int);\n")
            sql_b.write_bytes(b"ALTER TABLE t ADD COLUMN note text;\n")
            digest_a = hashlib.sha384(sql_a.read_bytes()).hexdigest()
            ledger = root / "cutover.json"
            ledger.write_text(
                json.dumps({"runner": "sqlx", "applied": [["0001_init.sql", digest_a]], "pending": ["0002_add.sql"]}),
                encoding="utf-8",
            )
            lbc.validate_pg_ledger(mig, ledger)

            bad_cases: list[dict[str, object]] = [
                {"runner": "other", "applied": [], "pending": []},
                {"runner": "sqlx", "applied": [["0001_init.sql", "0" * 96]], "pending": []},
                {"runner": "sqlx", "applied": [["../escape.sql", digest_a]], "pending": []},
                {"runner": "sqlx", "applied": [["0001_init.sql", digest_a]], "pending": ["0001_init.sql"]},
                {"runner": "sqlx", "applied": [], "pending": ["9999_missing.sql"]},
            ]
            for payload in bad_cases:
                ledger.write_text(json.dumps(payload), encoding="utf-8")
                with self.assertRaises(lbc.LiveBaseError):
                    lbc.validate_pg_ledger(mig, ledger)

    def test_main_validates_ledger_and_substitutes_base(self) -> None:
        sha = head_sha()
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            mig = root / "migrations"
            mig.mkdir()
            sql = mig / "0001_init.sql"
            sql.write_bytes(b"SELECT 1;\n")
            ledger = root / "cutover.json"
            ledger.write_text(
                json.dumps(
                    {
                        "runner": "sqlx",
                        "applied": [["0001_init.sql", hashlib.sha384(sql.read_bytes()).hexdigest()]],
                        "pending": [],
                    }
                ),
                encoding="utf-8",
            )
            out = root / "captured.txt"
            code = lbc.main(
                [
                    "--worker",
                    WORKER,
                    "--known",
                    f"{VERSION_ID}={sha}",
                    "--pg",
                    f"{mig}={ledger}",
                    "--",
                    sys.executable,
                    "-c",
                    f"from pathlib import Path; import sys; Path({str(out)!r}).write_text(sys.argv[1])",
                    "{base}",
                ],
                env={"CLOUDFLARE_ACCOUNT_ID": ACCOUNT, "CLOUDFLARE_API_TOKEN": TOKEN},
                fetch=fake_fetch(version={"id": VERSION_ID}),
            )
            self.assertEqual(code, 0)
            self.assertEqual(out.read_text(encoding="utf-8"), sha)

    def test_main_propagates_child_nonzero_exit(self) -> None:
        sha = head_sha()
        code = lbc.main(
            [
                "--worker",
                WORKER,
                "--",
                sys.executable,
                "-c",
                "import sys; sys.exit(7)",
                "--base",
                "{base}",
            ],
            env={"CLOUDFLARE_ACCOUNT_ID": ACCOUNT, "CLOUDFLARE_API_TOKEN": TOKEN},
            fetch=fake_fetch(version={"id": VERSION_ID, "annotations": {"workers/tag": sha}}),
        )
        self.assertEqual(code, 7)

    def test_parse_args_rejects_missing_or_empty_command(self) -> None:
        with self.assertRaises(lbc.LiveBaseError):
            lbc.parse_args(["--worker", WORKER])
        with self.assertRaises(lbc.LiveBaseError):
            lbc.parse_args(["--worker", WORKER, "--"])


if __name__ == "__main__":
    unittest.main()
