#!/usr/bin/env python3
"""Judge the bot's own database login from a saved `/readyz` body.

The serving bot checks its login against the runtime grants and reports only a
verdict, a finding count and a hash of its database name. This reads that body
on stdin, needs no credential, and says pass only for the expected build on the
pinned database:

    curl -s "$WORKER_URL/readyz" | python3 scripts/runtime_database_access.py \
        --expected-sha "$SHA" --expected-database "$DATABASE"

Exit 0 means pass. Exit 1 means fail, wrong build, wrong target or no verdict.
Exit 2 means bad arguments. Messages are fixed sentences that never echo input.
"""

import argparse
import hashlib
import re
import sys

from script_intake import decode_json, read_with_overflow

MAX_BYTES = 64 * 1024
SHA = re.compile(r"[0-9a-f]{40}")
TARGET = re.compile(r"[0-9a-f]{16}")
# Every message is one of these fixed sentences: output never carries input or
# a value read from the body, on success or failure.
UNAVAILABLE = "runtime database access could not be checked; read msg=runtime_database_access in the container logs"
FAILED = "runtime database access: fail; read msg=runtime_database_access in the container logs"


def target_of(database):
    return hashlib.sha256(database.encode("utf-8")).hexdigest()[:16]


def judge(raw, expected_sha, expected_database):
    """Return (exit code, message) for one `/readyz` body."""
    try:
        report = decode_json(raw)
    except (RecursionError, UnicodeDecodeError, ValueError):
        return 1, "readiness is not JSON"
    if not isinstance(report, dict):
        return 1, "readiness is not a JSON object"
    if report.get("build_revision") != expected_sha:
        return 1, "readiness is from another build: read the environment this SHA serves in"
    access = report.get("database_access")
    if not isinstance(access, dict):
        return 1, "readiness has no database access report: the serving build predates the check"
    verdict = access.get("verdict")
    if verdict == "unavailable":
        return 1, UNAVAILABLE
    target = access.get("target")
    if verdict not in ("pass", "fail") or not isinstance(target, str) or not TARGET.fullmatch(target):
        return 1, "readiness has a malformed database access report"
    if target != target_of(expected_database):
        return 1, "wrong target: the bot's database is not the pinned database"
    if verdict == "pass":
        return 0, "runtime database access: pass"
    findings = access.get("findings")
    if type(findings) is not int or findings < 1:
        return 1, "readiness has a malformed database access report"
    return 1, FAILED


class Parser(argparse.ArgumentParser):
    def error(self, message):
        # argparse quotes a rejected argument back; name the problem without it.
        self.reject("missing or unrecognized arguments")

    def reject(self, problem):
        self.exit(2, self.format_usage() + "error: " + problem + "\n")


def main(argv=None, stdin=None):
    parser = Parser(prog="runtime_database_access.py", description="Judge the bot's database login from /readyz.")
    parser.add_argument("--expected-sha", required=True, help="40-hex commit the environment serves")
    parser.add_argument("--expected-database", required=True, help="pinned database name (a var, never a URL)")
    args = parser.parse_args(argv)
    if not SHA.fullmatch(args.expected_sha):
        parser.reject("--expected-sha must be a 40-hex commit")
    database = args.expected_database.strip()
    try:
        database.encode("utf-8")
    except UnicodeEncodeError:
        database = ""
    if not database or any(mark in database for mark in "@/:?"):
        parser.reject("--expected-database must be a bare database name")
    raw = read_with_overflow(stdin or sys.stdin.buffer, MAX_BYTES)
    if len(raw) > MAX_BYTES:
        code, message = 1, "readiness is over the size cap"
    else:
        code, message = judge(raw, args.expected_sha, database)
    print(message, file=sys.stdout if code == 0 else sys.stderr)
    return code


if __name__ == "__main__":
    sys.exit(main())
