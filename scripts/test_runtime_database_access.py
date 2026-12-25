import io
import json
import unittest
from contextlib import redirect_stderr, redirect_stdout

import runtime_database_access as access

SHA = "a" * 40
HOST = "db.example.test"
DATABASE = "two_bot"
PINS = ["--expected-host", HOST, "--expected-database", DATABASE]
TARGET = access.target_of(HOST, 5432, DATABASE)


def body(**fields):
    report = {"build_revision": SHA, "components": [["gateway", "ready"]]}
    report.update(fields)
    return json.dumps(report).encode()


def run(raw, pins=PINS):
    out, err = io.StringIO(), io.StringIO()
    with redirect_stdout(out), redirect_stderr(err):
        code = access.main(["--expected-sha", SHA, *pins], io.BytesIO(raw))
    return code, out.getvalue() + err.getvalue()


def passing(target):
    return body(database_access={"verdict": "pass", "target": target})


class RuntimeDatabaseAccessTest(unittest.TestCase):
    def test_pass_needs_the_pinned_target_and_build(self):
        self.assertEqual(run(passing(TARGET)), (0, "runtime database access: pass\n"))
        self.assertEqual(run(passing(access.target_of("DB.Example.Test", 5432, DATABASE)))[0], 0)

    def test_same_database_name_on_another_cluster_or_branch_fails(self):
        for target in (access.target_of("other.example.test", 5432, DATABASE),
                       access.target_of(HOST, 5433, DATABASE),
                       access.target_of(HOST, 5432, DATABASE, "otherbranch"),
                       access.target_of(HOST, 5432, "two_bot_staging"),
                       "fa4746016297981a"):  # the hash of the name alone
            code, message = run(passing(target))
            self.assertEqual(code, 1, target)
            self.assertIn("wrong target", message)

    def test_branch_pin_selects_one_branch(self):
        host = "aws.connect.psdb.cloud"
        pins = ["--expected-host", host, "--expected-database", "postgres", "--expected-branch-id", "br1"]
        self.assertEqual(run(passing(access.target_of(host, 5432, "postgres", "br1")), pins)[0], 0)
        self.assertEqual(run(passing(access.target_of(host, 5432, "postgres", "br2")), pins)[0], 1)
        self.assertEqual(run(passing(access.target_of(host, 5432, "postgres")), pins)[0], 1)

    def test_fail_reports_the_count_and_points_to_the_logs(self):
        raw = body(database_access={"verdict": "fail", "target": TARGET, "findings": 3})
        code, message = run(raw)
        self.assertEqual(code, 1)
        self.assertEqual(message, access.FAILED + "\n")

    def test_unavailable_and_missing_reports_never_pass(self):
        for raw in (body(database_access={"verdict": "unavailable"}), body(), b"[]", b"not json",
                    body(database_access={"verdict": "pass", "target": "short"}),
                    body(database_access={"verdict": "fail", "target": TARGET, "findings": 0}),
                    body(database_access={"verdict": "fail", "target": TARGET, "findings": True})):
            self.assertEqual(run(raw)[0], 1, raw)

    def test_another_build_is_refused(self):
        raw = body(build_revision="b" * 40, database_access={"verdict": "pass", "target": TARGET})
        code, message = run(raw)
        self.assertEqual(code, 1)
        self.assertIn("another build", message)

    def test_messages_are_fixed_and_never_echo_input(self):
        secret = "postgres://user:pw@host/two_bot"
        raw = body(build_revision=secret, database_access={"verdict": secret, "target": secret, "findings": secret})
        for case in (raw, body(database_access={"verdict": secret}), secret.encode()):
            self.assertNotIn("pw@", run(case)[1])
        target = TARGET
        # Each pair differs only in data from the body: the output must not.
        pairs = (
            ({"verdict": "fail", "target": target, "findings": 3}, {"verdict": "fail", "target": target, "findings": 70}),
            ({"verdict": "pass", "target": "1" * 16}, {"verdict": "pass", "target": "2" * 16}),
            ({"verdict": "x"}, {"verdict": "y"}),
            ({"verdict": "unavailable", "findings": 1}, {"verdict": "unavailable", "findings": 9}),
        )
        for left, right in pairs:
            self.assertEqual(run(body(database_access=left)), run(body(database_access=right)))
        self.assertEqual(run(body(build_revision="b" * 40)), run(body(build_revision="c" * 40)))

    def test_incomplete_or_bad_pins_are_usage_errors(self):
        secret = "postgres://user:pw@host/two_bot"
        sha = ["--expected-sha", SHA]
        for args in (["--expected-sha", "abc", *PINS],
                     [*sha, "--expected-database", DATABASE],
                     [*sha, "--expected-host", HOST],
                     [*sha, "--expected-host", "aws.connect.psdb.cloud", "--expected-database", "postgres"],
                     [*sha, *PINS, "--expected-branch-id", "a/b"],
                     [*sha, *PINS, "--expected-port", "0"],
                     [*sha, *PINS, "--expected-port", "x" + secret],
                     [*sha, "--expected-host", secret, "--expected-database", DATABASE],
                     [*sha, "--expected-host", HOST, "--expected-database", "postgres://h/db"],
                     [*sha, "--expected-host", HOST, "--expected-database", " "],
                     [*sha, "--expected-host", HOST, "--expected-database", "two_bot\udcff"],
                     [*sha, *PINS, secret],
                     [*sha, *PINS, "--" + secret]):
            err = io.StringIO()
            with redirect_stderr(err), self.assertRaises(SystemExit) as raised:
                access.main(args, io.BytesIO(b"{}"))
            self.assertEqual(raised.exception.code, 2, args)
            self.assertNotIn("pw@", err.getvalue())

    def test_oversized_body_is_refused(self):
        self.assertEqual(run(b" " * (access.MAX_BYTES + 1))[0], 1)


if __name__ == "__main__":
    unittest.main()
