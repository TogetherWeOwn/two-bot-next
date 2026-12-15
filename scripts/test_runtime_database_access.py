import io
import json
import unittest
from contextlib import redirect_stderr, redirect_stdout

import runtime_database_access as access

SHA = "a" * 40
DATABASE = "two_bot"


def body(**fields):
    report = {"build_revision": SHA, "components": [["gateway", "ready"]]}
    report.update(fields)
    return json.dumps(report).encode()


def run(raw, sha=SHA, database=DATABASE):
    out, err = io.StringIO(), io.StringIO()
    with redirect_stdout(out), redirect_stderr(err):
        code = access.main(["--expected-sha", sha, "--expected-database", database], io.BytesIO(raw))
    return code, out.getvalue() + err.getvalue()


class RuntimeDatabaseAccessTest(unittest.TestCase):
    def test_pass_needs_the_pinned_database_and_build(self):
        code, message = run(body(database_access={"verdict": "pass", "target": access.target_of(DATABASE)}))
        self.assertEqual((code, message), (0, "runtime database access: pass\n"))

    def test_wrong_target_fails_even_when_the_login_passes(self):
        code, message = run(body(database_access={"verdict": "pass", "target": access.target_of("two_bot_staging")}))
        self.assertEqual(code, 1)
        self.assertIn("wrong target", message)

    def test_fail_reports_the_count_and_points_to_the_logs(self):
        raw = body(database_access={"verdict": "fail", "target": access.target_of(DATABASE), "findings": 3})
        code, message = run(raw)
        self.assertEqual(code, 1)
        self.assertEqual(message, access.FAILED + "\n")

    def test_unavailable_and_missing_reports_never_pass(self):
        for raw in (body(database_access={"verdict": "unavailable"}), body(), b"[]", b"not json",
                    body(database_access={"verdict": "pass", "target": "short"}),
                    body(database_access={"verdict": "fail", "target": access.target_of(DATABASE), "findings": 0}),
                    body(database_access={"verdict": "fail", "target": access.target_of(DATABASE), "findings": True})):
            self.assertEqual(run(raw)[0], 1, raw)

    def test_another_build_is_refused(self):
        raw = body(build_revision="b" * 40, database_access={"verdict": "pass", "target": access.target_of(DATABASE)})
        code, message = run(raw)
        self.assertEqual(code, 1)
        self.assertIn("another build", message)

    def test_messages_are_fixed_and_never_echo_input(self):
        secret = "postgres://user:pw@host/two_bot"
        raw = body(build_revision=secret, database_access={"verdict": secret, "target": secret, "findings": secret})
        for case in (raw, body(database_access={"verdict": secret}), secret.encode()):
            self.assertNotIn("pw@", run(case)[1])
        target = access.target_of(DATABASE)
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

    def test_bad_pins_are_usage_errors(self):
        secret = "postgres://user:pw@host/two_bot"
        for args in (["--expected-sha", "abc", "--expected-database", DATABASE],
                     ["--expected-sha", SHA, "--expected-database", "postgres://h/db"],
                     ["--expected-sha", SHA, "--expected-database", " "],
                     ["--expected-sha", SHA, "--expected-database", "two_bot\udcff"],
                     ["--expected-sha", SHA, "--expected-database", DATABASE, secret],
                     ["--expected-sha", SHA, "--expected-database", DATABASE, "--" + secret]):
            err = io.StringIO()
            with redirect_stderr(err), self.assertRaises(SystemExit) as raised:
                access.main(args, io.BytesIO(b"{}"))
            self.assertEqual(raised.exception.code, 2, args)
            self.assertNotIn("pw@", err.getvalue())

    def test_oversized_body_is_refused(self):
        self.assertEqual(run(b" " * (access.MAX_BYTES + 1))[0], 1)


if __name__ == "__main__":
    unittest.main()
