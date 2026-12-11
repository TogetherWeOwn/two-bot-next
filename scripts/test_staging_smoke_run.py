import io
import json
import os
import re
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_run_record  # noqa: E402
import staging_smoke_run as smoke  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
ORIGIN = "https://two-bot-next-staging.example-sub.workers.dev"
STAGING_GUILD = "1545644954272137297"
LIVE_GUILD = "326474832151838730"
OTHER_GUILD = "9999999999999999999"
STAGING_APP = "1469137636663758888"
OTHER_APP = "1111111111111111111"
TOKEN = "RAW_SECRET_SENTINEL_never_disclose_bot_token"
SHA = "d111423bd7501e332ce6d1583f352f0028650ca1"
OTHER_SHA = "0123456789abcdef0123456789abcdef01234567"
WORKER_VERSION = "6a4624df-01a0-4979-968e-87324616b8f6"
API = "https://discord.com/api/v10"
LIST_URL = f"{API}/applications/{STAGING_APP}/guilds/{STAGING_GUILD}/commands"

READY = {
    "components": [["process", "ready"], ["gateway", "ready"],
                   ["database", "ready"], ["token_invalid", "ready"]],
    "jobs": {},
    "build_revision": SHA,
    "build_id": "37512552064-1",
}
PUBLISHED = json.loads(smoke.PUBLISH_SET.read_text(encoding="utf-8"))["builtins_in_publish_order"]

def command(name, index):
    # Discord command objects always carry the owning application_id.
    return {"id": str(2000000000000000000 + index), "name": name, "type": 1,
            "application_id": STAGING_APP, "guild_id": STAGING_GUILD,
            "version": str(1000000000000000000 + index)}

def commands(*names):
    return [command(name, index) for index, name in enumerate(names)]

def json_body(value, status=200):
    return status, json.dumps(value).encode()

class SmokeRunTests(unittest.TestCase):
    def setUp(self):
        for opener in (smoke.health_probe.urllib.request.OpenerDirector,):
            guard = mock.patch.object(opener, "open",
                                      side_effect=AssertionError("network access in a unit test"))
            guard.start()
            self.addCleanup(guard.stop)
        self.health_requested = []
        self.discord_requested = []
        tmp = tempfile.TemporaryDirectory(dir=os.getenv("PAPERCLIP_RUN_SCRATCH_DIR"))
        self.addCleanup(tmp.cleanup)
        self.record = Path(tmp.name) / "record.json"

    def health_fetch(self, health=None, readyz=None, headers=None):
        health = health if health is not None else (200, {}, b'{"status":"ok"}')
        readyz = readyz if readyz is not None else (
            200, headers if headers is not None else {"x-two-worker-version": WORKER_VERSION},
            json.dumps(READY).encode())

        def fake(url):
            self.health_requested.append(url)
            response = {ORIGIN + "/health": health, ORIGIN + "/readyz": readyz}[url]
            if isinstance(response, Exception):
                raise response
            return response
        return fake

    def discord_fetch(self, names=None, identity=None, list_response=None, detail=None):
        names = PUBLISHED if names is None else names
        entries = commands(*names)
        by_name = {entry["name"]: entry for entry in entries}
        routes = {f"{API}/users/@me": identity or json_body({"id": STAGING_APP}),
                  LIST_URL: list_response or json_body(entries)}
        for name, entry in by_name.items():
            routes[f"{LIST_URL}/{entry['id']}"] = (detail or {}).get(name) or json_body(entry)

        def fake(url):
            self.discord_requested.append(url)
            if url not in routes:
                raise AssertionError(f"unexpected offline fixture route: {url}")
            response = routes[url]
            if isinstance(response, Exception):
                raise response
            return response
        return fake

    def drive(self, *, health=None, discord=None, guild=STAGING_GUILD, extra=(), token=TOKEN):
        out = io.StringIO()
        argv = ["--staging-url", ORIGIN, "--guild-id", guild, "--record", str(self.record),
                "--tester", "QA", *extra]
        with mock.patch.dict(os.environ, {"DISCORD_STAGING_BOT_TOKEN": token}, clear=True), \
                redirect_stdout(out):
            code = smoke.main(argv, health_fetch=health or self.health_fetch(),
                              discord_fetch=discord or self.discord_fetch())
        return code, out.getvalue()

    def written(self):
        return json.loads(self.record.read_text(encoding="utf-8"))

    def rows(self, record):
        return {row["name"]: row for row in record["commands"]}

    def assert_no_request(self):
        self.assertEqual(self.health_requested, [])
        self.assertEqual(self.discord_requested, [])
        self.assertFalse(self.record.exists())

    def test_live_guild_aborts_before_any_request(self):
        code, out = self.drive(guild=LIVE_GUILD)
        self.assertEqual(code, 2)
        self.assertIn("live guild id must never be smoked", out)
        self.assert_no_request()

    def test_unknown_or_missing_guild_refuses(self):
        for guild in (OTHER_GUILD, "", "01545644954272137297", " " + STAGING_GUILD):
            with self.subTest(guild=guild):
                code, _ = self.drive(guild=guild)
                self.assertEqual(code, 2)
                self.assert_no_request()

    def test_non_staging_origin_refuses(self):
        for url in ("https://go.two.gg", "https://two-bot-next.5150.workers.dev",
                    "http://two-bot-next-staging.x.workers.dev", ""):
            with self.subTest(url=url):
                out = io.StringIO()
                argv = ["--staging-url", url, "--guild-id", STAGING_GUILD,
                        "--record", str(self.record)]
                with mock.patch.dict(os.environ, {"DISCORD_STAGING_BOT_TOKEN": TOKEN}, clear=True), \
                        redirect_stdout(out):
                    code = smoke.main(argv, health_fetch=self.health_fetch(),
                                      discord_fetch=self.discord_fetch())
                self.assertEqual(code, 2)
                self.assert_no_request()

    def test_malformed_remote_pair_cannot_supply_record_identity(self):
        for revision, build_id in ((SHA, "9" * 5000 + "-1"),
                                   (SHA, "1-" + "9" * 21),
                                   (SHA, "unknown"),
                                   ("unknown", "37512552064-1"),
                                   (SHA, ["rejected-build-sentinel"]),
                                   (["rejected-revision-sentinel"], "37512552064-1")):
            with self.subTest(revision=revision, build_id=build_id):
                report = dict(READY, build_revision=revision, build_id=build_id)
                run = smoke.Run()
                args = smoke.parse_args(["--expected-sha", SHA])
                smoke.health_rows(args, ORIGIN, run, self.health_fetch(
                    readyz=(200, {}, json.dumps(report).encode())))
                self.assertIsNone(run.build_revision)
                self.assertIsNone(run.build_id)
                self.assertIsNone(smoke.build_record(args, run,
                                                    "2026-10-19T10:00:00Z",
                                                    "2026-10-19T10:00:01Z"))
                self.assertEqual(run.rows[-1].result, "fail")

    def test_present_gated_detail_refusal_fails_with_safe_signature(self):
        detail = {"attendance": OSError("unreachable")}
        code, out = self.drive(discord=self.discord_fetch(detail=detail))
        self.assertEqual(code, 1)
        record = self.written()
        self.assertEqual(record["verdict"]["disposition"], "NEEDS WORK")
        row = self.rows(record)["/attendance (registry read)"]
        self.assertEqual(row["result"], "fail")
        self.assertEqual(row["failure_signature"], smoke.SIGNATURE_DISCORD)
        self.assertNotIn(TOKEN, out)
        self.assertNotIn(TOKEN, json.dumps(record))

    def test_parked_container_is_a_failure_not_a_pass(self):
        parked = dict(READY, components=[["process", "ready"], ["gateway", "down"],
                                         ["database", "ready"], ["token_invalid", "ready"]])
        down = self.health_fetch(readyz=(503, {}, json.dumps(parked).encode()))
        code, _ = self.drive(health=down)
        self.assertEqual(code, 1)
        self.assertEqual(self.rows(self.written())["GET /readyz"]["result"], "fail")

    def test_mismatched_revision_never_borrows_the_serving_builds_run_id(self):
        code, out = self.drive(extra=("--expected-sha", OTHER_SHA))
        self.assertEqual(code, 1)
        self.assertFalse(self.record.exists())
        self.assertIn("no run record written", out)
        self.assertIn("FAIL    readyz build identity", out)

    def test_unadmitted_list_id_is_never_read_or_echoed(self):
        sentinel = "REMOTE_REGISTRY_SENTINEL"
        entries = commands(*PUBLISHED)
        entries[0]["id"] = "1/" + sentinel
        code, out = self.drive(discord=self.discord_fetch(list_response=json_body(entries)))
        self.assertEqual(code, 1)
        self.assertFalse([url for url in self.discord_requested if sentinel in url])
        record = self.written()
        row = self.rows(record)["/rank (registry read)"]
        self.assertEqual(row["result"], "fail")
        self.assertEqual(row["failure_signature"], smoke.SIGNATURE_DETAIL)
        self.assertEqual(self.rows(record)["/leaderboard (registry read)"]["result"], "pass")
        self.assertNotIn(sentinel, out)
        self.assertNotIn(sentinel, json.dumps(record))

    def test_foreign_application_token_is_refused_and_not_retried(self):
        discord = self.discord_fetch(identity=json_body({"id": OTHER_APP}))
        code, _ = self.drive(discord=discord)
        self.assertEqual(code, 1)
        row = self.rows(self.written())["identity and command list"]
        self.assertEqual(row["result"], "fail")
        self.assertEqual(row["failure_signature"], smoke.SIGNATURE_DISCORD)
        self.assertEqual(self.discord_requested, [f"{API}/users/@me"])

    def test_token_never_reaches_output_or_record(self):
        discord = self.discord_fetch(identity=(401, TOKEN.encode()))
        for case in (self.discord_fetch(), discord):
            with self.subTest(case=case is discord):
                self.record.unlink(missing_ok=True)
                _, out = self.drive(discord=case)
                self.assertNotIn(TOKEN, out)
                if self.record.exists():
                    self.assertNotIn(TOKEN, self.record.read_text(encoding="utf-8"))

    def test_invalid_record_never_echoes_secret_shaped_tester(self):
        for prefix in ("gh" + "p_", "xox" + "b-", "BEGIN " + "PRIVATE KEY "):
            with self.subTest(kind=prefix.split()[0]):
                sentinel = prefix + "SyntheticPayloadNeverEcho42"
                err = io.StringIO()
                with redirect_stderr(err):
                    code, out = self.drive(extra=("--tester", sentinel))
                self.assertEqual(code, 1)
                self.assertIn("record invalid: $.tester.identity: public-safety scan hit ", out)
                for text in (out, err.getvalue()):
                    self.assertFalse(sentinel in text, "secret-shaped sentinel leaked")
                    self.assertFalse("SyntheticPayloadNeverEcho42" in text, "secret payload leaked")
                self.assertFalse(self.record.exists())
                record = smoke.build_record(smoke.parse_args([
                    "--guild-id", STAGING_GUILD, "--tester", sentinel,
                    "--expected-sha", SHA, "--deploy-run-id", "42",
                ]), smoke.Run(), smoke.utc(), smoke.utc())
                errors = smoke.validate_record(record)
                self.assertFalse(sentinel in "\n".join(errors), "returned errors leaked sentinel")


class RunRecordValidatorTests(unittest.TestCase):
    def test_oversized_document_is_refused_before_decoding(self):
        limit = check_run_record.MAX_DOCUMENT_BYTES
        with tempfile.TemporaryDirectory(dir=os.getenv("PAPERCLIP_RUN_SCRATCH_DIR")) as tmp:
            path = Path(tmp) / "record.json"
            path.write_bytes(b'"' + b"a" * (limit - 1) + b'"')
            with self.assertRaises(check_run_record.DocumentTooLargeError):
                check_run_record.load_document(path)

    def test_unsafe_record_reports_only_redacted_safety_hits(self):
        schema = {"type": "object", "additionalProperties": False,
                  "properties": {"tester": {"enum": ["a"]}}}
        record = {"tester": "ghp_" + "SyntheticPayloadNeverEcho42",
                  "ghp_" + "SyntheticKeyNeverEcho42": 1}
        errors = check_run_record.validate(record, schema)
        self.assertTrue(errors)
        for error in errors:
            self.assertIn("public-safety scan hit", error)
        self.assertNotIn("SyntheticKeyNeverEcho42", "\n".join(errors))

    def test_pass_over_a_failed_command_is_rejected_without_echo(self):
        record = {"verdict": {"disposition": "PASS"},
                  "commands": [{"command": "SyntheticCommandNeverEcho42", "result": "fail"}]}
        errors = check_run_record.validate(record, {})
        self.assertIn("$.verdict.disposition: PASS contradicts", "\n".join(errors))
        self.assertNotIn("SyntheticCommandNeverEcho42", "\n".join(errors))


if __name__ == "__main__":
    unittest.main()
