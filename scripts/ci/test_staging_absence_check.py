from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch
from urllib.parse import unquote, urlsplit

import yaml

import staging_absence_check as gate

ROOT = gate.ROOT
WORKFLOWS = {path.name: yaml.safe_load(path.read_text()) for path in (ROOT / ".github/workflows").glob("*.yml")}
NAME = "staging-absence-check.yml"
SHA = "a" * 40
HOME, GONE, REAL = "923456789012345601", "923456789012345602", "923456789012345699"
TOKEN, PASSWORD = "synthetic-token", "synthetic-password"
URL = f"postgres://plan.branch1:{PASSWORD}@db.staging.example:5432/synthetic?sslmode=verify-full"
ENV = {"STAGING_ABSENCE_DATABASE_URL": URL, "STAGING_ABSENCE_DISCORD_TOKEN": TOKEN,
       "STAGING_ABSENCE_SERVERS": f"{HOME},{GONE}", "GITHUB_SHA": SHA, "GITHUB_RUN_ATTEMPT": "1"}
CLEAR = ("staging absence check: no missed server removal found in this one reading. "
         "Member deletion requests were not checked. This is not clearance.\n")
REVIEW = {"type": "required_reviewers", "prevent_self_review": True, "reviewers": [{"type": "User", "reviewer": {"id": 7}}]}


def report(**changes):
    return {"report": "absent-servers", "target": "staging", "source_sha": SHA,
            "as_of": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"), "state": "clear", "findings": [],
            "kept_after_purge": "none", "reasons": [], "queue_access": {
                "runtime_group_now": True, "runtime_group_since": None, "migration_started_at": None}, **changes}


def received(pipe):
    """What a child wrote, or an empty text when it never ran."""
    try:
        return os.read(pipe, 65536).decode()
    except BlockingIOError:
        return ""
    finally:
        os.close(pipe)


def check(env=ENV, body=None, code=0, main=SHA, login="t", servers=(HOME,), status=200):
    """The public output and exit of one check, and what each child and Discord received."""
    asked = []

    class Discord(BaseHTTPRequestHandler):
        def do_GET(self):
            asked.append((self.path, self.headers["Authorization"]))
            answer = json.dumps([{"id": server} for server in servers]).encode()
            self.send_response(status)
            self.send_header("Content-Length", str(len(answer)))
            self.end_headers()
            self.wfile.write(answer)

        def log_message(self, *_):
            pass

    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Discord) as discord:
        threading.Thread(target=discord.serve_forever, args=(0.01,), daemon=True).start()
        root = Path(directory)
        (root / "wrangler").mkdir()
        (root / "wrangler/wrangler.toml").write_text((ROOT / "wrangler/wrangler.toml").read_text())
        body = report() if body is None else body
        outputs = {"git": f"{main}\trefs/heads/main\n", "psql": f"{login}\n",
                   "target/debug/staging-migrate": body if isinstance(body, str) else json.dumps(body)}
        # Each child reports through named pipes, so what it was given stays in memory and never reaches the disk.
        pipes = {}
        for child, output in outputs.items():
            path = root / child
            path.parent.mkdir(parents=True, exist_ok=True)
            Path(f"{path}.out").write_text(output)
            for part in ("env", "args"):
                os.mkfifo(f"{path}.{part}")
                pipes[child, part] = os.open(f"{path}.{part}", os.O_RDWR | os.O_NONBLOCK)
            path.write_text(f'#!/bin/sh\nenv > "$0.env"; echo "$@" > "$0.args"\ncat "$0.out"; echo "{HOME}" >&2; env >&2\n'
                            f'exit {code if child.startswith("target") else 0}\n')
            path.chmod(0o755)
        printed = io.StringIO()
        with patch.multiple(gate, ROOT=root, DISCORD=f"http://127.0.0.1:{discord.server_port}",
                            STAGING_TARGET=gate.target_of("db.staging.example", 5432, "synthetic", "branch1")), \
                patch.dict("os.environ", {"PATH": f"{root}:/usr/bin:/bin", **env}), \
                redirect_stdout(printed), redirect_stderr(printed):
            exit_code = gate.main(["check"], env)
        discord.shutdown()
        told = {name: received(pipe) for name, pipe in pipes.items()}
        seen = {child: (told[child, "env"], told[child, "args"]) for child in outputs if told[child, "env"]}
    return exit_code, printed.getvalue(), seen, asked


class CheckTests(unittest.TestCase):
    def refuses(self, word, **case):
        code, printed, seen, _ = check(**case)
        self.assertEqual((code, printed), (1, f"staging absence check: refused ({word})\n"))
        return seen

    def test_an_explicit_clear_passes_and_each_child_sees_only_its_own_secret(self):
        code, printed, seen, asked = check()
        self.assertEqual((code, printed), (0, CLEAR))
        self.assertEqual(asked, [("/users/@me/guilds?limit=200", f"Bot {TOKEN}")])
        holds = {child: (PASSWORD in env, TOKEN in env) for child, (env, _) in seen.items()}
        self.assertEqual(holds, {"git": (False, False), "psql": (True, False), "target/debug/staging-migrate": (True, True)})
        for child in ("psql", "target/debug/staging-migrate"):
            self.assertIn("PGOPTIONS=-c default_transaction_read_only=on\n", seen[child][0])
        arguments = seen["target/debug/staging-migrate"][1]
        self.assertTrue(arguments.startswith(f"--target staging --absent-servers --source-sha {SHA} "))
        self.assertNotIn("--apply", arguments)

    def test_missing_or_malformed_settings_start_nothing(self):
        for name in ENV:
            word = "dispatch_again" if name == "GITHUB_RUN_ATTEMPT" else "missing_input"
            with self.subTest(name):
                self.assertEqual(self.refuses(word, env=ENV | {name: ""}), {})
        for change in ({"STAGING_ABSENCE_SERVERS": "every"}, {"STAGING_ABSENCE_SERVERS": f"{HOME},"},
                       {"STAGING_ABSENCE_DISCORD_TOKEN": "two\nlines"}, {"STAGING_ABSENCE_DATABASE_URL": "not-a-url"},
                       {"STAGING_ABSENCE_DATABASE_URL": URL.replace("postgres:", "https:")},
                       {"STAGING_ABSENCE_DATABASE_URL": f"{URL}&%6Fptions=-c%20default_transaction_read_only%3Doff"},
                       {"STAGING_ABSENCE_DATABASE_URL": f"{URL}&options[default_transaction_read_only]=off"}):
            with self.subTest(change):
                self.assertEqual(self.refuses("malformed_input", env=ENV | change), {})

    def test_only_the_required_sslmode_may_be_set_in_the_url(self):
        bare = URL.partition("?")[0]
        for url in (bare, f"{bare}?", f"{bare}?sslmode=", f"{bare}?sslmode=require", f"{bare}?sslmode=disable", f"{bare}?ssl-mode=verify-full",
                    f"{URL}#x", URL.replace(f":{PASSWORD}", ""), URL.replace(PASSWORD, ""),
                    *(f"{URL}&{more}" for more in ("", "sslmode=verify-full", "sslmode=disable", "user=other.branch1", "password=other", "host=other.example",
                                                   "hostaddr=203.0.113.7", "port=6432", "dbname=other", "sslrootcert=/tmp/ca.pem", "%75ser=other.branch1"))):
            with self.subTest(url):
                self.assertEqual(self.refuses("malformed_input", env=ENV | {"STAGING_ABSENCE_DATABASE_URL": url}), {})

    def test_the_command_gets_the_login_that_was_checked(self):
        for stored in (URL, URL.replace("postgres:", "postgresql:").replace(":5432", ""), URL.replace("plan.", "pl%40n%2F.").replace(PASSWORD, "p%40ss:%2F%3Fuser=other%23@x")):
            with self.subTest(stored):
                code, printed, seen, _ = check(env=ENV | {"STAGING_ABSENCE_DATABASE_URL": stored})
                self.assertEqual((code, printed), (0, CLEAR))
                psql, command = (dict(line.split("=", 1) for line in seen[child][0].splitlines()) for child in ("psql", "target/debug/staging-migrate"))
                url = urlsplit(command["TWO_BOT_STAGING_PLAN_DATABASE_URL"])
                self.assertEqual((unquote(url.username), unquote(url.password), url.hostname, str(url.port), url.path[1:], url.query),
                                 tuple(psql[name] for name in ("PGUSER", "PGPASSWORD", "PGHOST", "PGPORT", "PGDATABASE")) + (f"sslmode={psql['PGSSLMODE']}",))

    def test_another_database_is_refused_before_any_connection(self):
        for old, new in (("db.staging", "db.production"), ("5432", "6432"), ("/synthetic", "/two_bot"), ("branch1", "branch2")):
            with self.subTest(new):
                self.assertEqual(self.refuses("wrong_target", env=ENV | {"STAGING_ABSENCE_DATABASE_URL": URL.replace(old, new)}), {})

    def test_the_check_is_off_until_a_reviewed_target_is_committed(self):
        with patch.object(gate, "STAGING_TARGET", ""), redirect_stdout(io.StringIO()) as printed:
            self.assertEqual(gate.main(["check"], ENV), 1)
        self.assertIn("(target_not_pinned)", printed.getvalue())

    def test_a_full_page_of_servers_is_refused_because_it_may_hide_others(self):
        servers = [str(int(HOME) + offset) for offset in range(200)]
        self.refuses("not_synthetic", env=ENV | {"STAGING_ABSENCE_SERVERS": ",".join(servers)}, servers=servers)

    def test_a_stale_revision_rerun_writable_login_or_real_server_never_reaches_the_command(self):
        for word, case in (("stale_revision", {"main": "b" * 40}), ("dispatch_again", {"env": ENV | {"GITHUB_RUN_ATTEMPT": "2"}}),
                           ("login_not_read_only", {"login": "f"}), ("login_not_read_only", {"login": ""}),
                           ("not_synthetic", {"servers": (HOME, REAL)}),
                           *(("server_list_unavailable", {"status": status}) for status in (302, 401, 429, 503))):
            with self.subTest(word, case=case):
                self.assertNotIn("target/debug/staging-migrate", self.refuses(word, **case))

    def test_only_a_whole_fresh_clear_reading_at_exit_zero_passes(self):
        old = (datetime.now(timezone.utc) - timedelta(minutes=5)).strftime("%Y-%m-%dT%H:%M:%SZ")
        no_access = {"runtime_group_now": False, "runtime_group_since": None, "migration_started_at": None}
        whole = json.dumps(report())
        for word, case in (
            ("read_failed", {"code": 1}), ("read_failed", {"code": 2}),
            ("open", {"body": report(state="open", findings=["absent_not_queued"])}),
            ("open", {"body": report(state="open", findings=["absent_queued"], reasons=["membership_unavailable"])}),
            ("unverified", {"body": report(state="unverified", reasons=["partial_membership"])}),
            ("wrong_target", {"body": report(target="production")}),
            ("stale_revision", {"body": report(source_sha="b" * 40)}),
            ("stale_reading", {"body": report(as_of=old)}),
            *(("malformed_report", {"body": body}) for body in (
                "", "null", "[]", "clear", whole[:-1], whole * 2, whole.replace('"state"', '"state": "open", "state"'),
                report(state="clean"), report(state=None), report(findings=["absent_queued"]), report(reasons=["stale_membership"]),
                report(findings=None), report(findings=[{}]), report(report="deletion-status"), report(as_of="now"), report(count=3),
                report(kept_after_purge=[]), report(queue_access=None), report(queue_access=no_access),
                report(queue_access={"runtime_group_now": True}),
                report(queue_access=report()["queue_access"] | {"extra": None}),
                report(queue_access=no_access | {"runtime_group_now": "yes"}),
                {key: value for key, value in report().items() if key != "reasons"})),
        ):
            with self.subTest(word=word, case=case):
                self.refuses(word, **case)

    def test_queue_timestamps_are_null_or_what_the_command_writes(self):
        def access(**changes):
            return report(queue_access=report()["queue_access"] | changes)

        now = datetime.now(timezone.utc)
        text = "%Y-%m-%dT%H:%M:%SZ"
        # The command rounds the grant's time up, so it can be just ahead of `as_of`.
        for value in (None, "2024-02-29T23:59:59Z", (now + timedelta(seconds=2)).strftime(text)):
            for name in ("runtime_group_since", "migration_started_at"):
                with self.subTest(name, value=value):
                    self.assertEqual(check(body=access(**{name: value}))[:2], (0, CLEAR))
        both = access(runtime_group_since="2026-11-03T04:05:06Z", migration_started_at="2026-11-03T04:05:06Z")
        self.assertEqual(check(body=both)[:2], (0, CLEAR))
        for value in ({}, [], False, 0, "", "nonsense", "infinity", "2026-02-31T12:00:00Z", "2025-02-29T12:00:00Z",
                      "2026-01-01T24:00:00Z", "2026-01-01T00:00:60Z", "2026-1-3T4:5:6Z", "2026-11-03 04:05:06Z", "2026-11-03T04:05:06",
                      "2026-11-03T04:05:06+00:00", "2026-11-03T04:05:06.123Z", "2026-11-03T04:05:06Z\n", (now + timedelta(days=1)).strftime(text)):
            for name in ("runtime_group_since", "migration_started_at"):
                with self.subTest(name, value=value):
                    self.refuses("malformed_report", body=access(**{name: value}))

    def test_the_reading_time_must_be_written_in_full(self):
        at = datetime(2026, 1, 2, 3, 4, 5, tzinfo=timezone.utc)
        gate.judge(json.dumps(report(as_of="2026-01-02T03:04:05Z")).encode(), SHA, at, at)
        with self.assertRaisesRegex(gate.Refused, "malformed_report"):
            gate.judge(json.dumps(report(as_of="2026-1-2T3:4:5Z")).encode(), SHA, at, at)

    def test_a_report_that_is_not_utf_8_is_refused(self):
        now = datetime.now(timezone.utc)
        with self.assertRaisesRegex(gate.Refused, "malformed_report"):
            gate.judge(json.dumps(report()).encode("utf-16"), SHA, now, now)


class GuardTests(unittest.TestCase):
    def guard(self, env=None, event=None, main=SHA, branches=("main",), total=None, **settings):
        answers = {
            "git/ref/heads/main": {"object": {"type": "commit", "sha": main}},
            f"environments/{gate.ENVIRONMENT}": {
                "name": gate.ENVIRONMENT, "can_admins_bypass": False,
                "deployment_branch_policy": {"custom_branch_policies": True, "protected_branches": False},
                "protection_rules": [{"type": "branch_policy"}, REVIEW],
                **settings},
            f"environments/{gate.ENVIRONMENT}/deployment-branch-policies?per_page=2": {
                "total_count": len(branches) if total is None else total, "branch_policies": [{"type": "branch", "name": name} for name in branches]},
        }
        with tempfile.TemporaryDirectory() as directory, redirect_stdout(io.StringIO()) as printed:
            path = Path(directory, "event.json")
            path.write_text(json.dumps({"ref": "refs/heads/main", "inputs": None, **(event or {})}))
            with patch.object(gate, "github_get", answers.__getitem__):
                code = gate.main(["guard"], {
                    "GITHUB_REPOSITORY": gate.REPO, "GITHUB_REF": "refs/heads/main", "GITHUB_SHA": SHA, "GITHUB_WORKFLOW_SHA": SHA,
                    "GITHUB_REF_PROTECTED": "true", "GITHUB_EVENT_PATH": str(path), **(env or {})})
        return code, printed.getvalue()

    def test_only_current_main_and_a_protected_environment_are_admitted(self):
        self.assertEqual(self.guard(), (0, "staging absence check: admitted\n"))
        for case in (
            {"main": "b" * 40}, {"env": {"GITHUB_REF": "refs/heads/other"}}, {"env": {"GITHUB_REF_PROTECTED": "false"}},
            {"env": {"GITHUB_REPOSITORY": "someone/fork"}}, {"event": {"inputs": {"target": "production"}}},
            {"branches": ("main", "other")}, {"branches": ("*",)}, {"total": 2}, {"deployment_branch_policy": None},
            {"deployment_branch_policy": {"custom_branch_policies": False, "protected_branches": False}},
            {"deployment_branch_policy": {"custom_branch_policies": True, "protected_branches": True}},
            {"can_admins_bypass": True}, {"can_admins_bypass": None}, {"protection_rules": []},
            {"protection_rules": [{"type": "required_reviewers", "reviewers": []}]}, {"name": "staging"},
        ):
            with self.subTest(case):
                code, printed = self.guard(**case)
                self.assertEqual(code, 1)
                self.assertRegex(printed, r"^staging absence check: refused \([a-z_]+\)\n$")


    def test_approval_must_come_from_a_named_person_who_did_not_start_the_run(self):
        def without(key):
            return {name: value for name, value in REVIEW.items() if name != key}

        team, nobody = {"type": "Team", "reviewer": {"id": 7}}, {"type": "User", "reviewer": {"id": 0}}
        for rules in (None, [None], [], [REVIEW, REVIEW], [REVIEW, REVIEW | {"prevent_self_review": False}], [without("prevent_self_review")], [without("reviewers")],
                      [without("type")], *([REVIEW | {"prevent_self_review": value}] for value in (False, None, 1, "true")),
                      *([REVIEW | {"reviewers": value}] for value in (None, [], {}, [None], [{}], [{"type": "User"}], [team], [nobody], [*REVIEW["reviewers"], team]))):
            with self.subTest(rules):
                code, printed = self.guard(protection_rules=rules and [{"type": "branch_policy"}, *rules])
                self.assertEqual(code, 1)
                self.assertRegex(printed, r"refused \((environment_not_protected|invalid_api_schema)\)")


class WorkflowTests(unittest.TestCase):
    def test_no_migration_environment_receives_discord_and_no_other_job_uses_this_one(self):
        migration = 0
        for name, workflow in WORKFLOWS.items():
            for job in workflow["jobs"].values():
                environment = job.get("environment", "")
                environment = environment["name"] if isinstance(environment, dict) else environment
                text = json.dumps([workflow.get("env"), job])
                if "migrate" in environment:
                    migration += 1
                    self.assertNotRegex(text, "(?i)discord", f"{name}: {environment}")
                if name != NAME:
                    self.assertNotEqual(environment, gate.ENVIRONMENT, name)
                    self.assertNotIn("STAGING_ABSENCE", text, name)
        self.assertGreaterEqual(migration, 5)

    def test_the_workflow_is_manual_takes_no_input_uploads_nothing_and_cannot_skip_to_green(self):
        workflow = WORKFLOWS[NAME]
        self.assertEqual(workflow[True], {"workflow_dispatch": None})
        self.assertEqual(workflow["permissions"], {})
        self.assertIn("not clearance", workflow["run-name"])
        guard, read = workflow["jobs"]["guard"], workflow["jobs"]["check"]
        self.assertEqual((read["needs"], read["environment"], read["permissions"]), ("guard", gate.ENVIRONMENT, {"contents": "read"}))
        self.assertNotIn("environment", guard)
        self.assertNotIn("secrets.", json.dumps(guard))
        for part in (guard, read, *guard["steps"], *read["steps"]):
            self.assertFalse({"if", "continue-on-error"} & set(part))
        self.assertEqual([step for step in read["steps"] if "secrets." in json.dumps(step)], read["steps"][-1:])
        self.assertEqual({step["uses"].split("@")[0] for job in (guard, read) for step in job["steps"] if "uses" in step}, {"actions/checkout"})


if __name__ == "__main__":
    unittest.main()
