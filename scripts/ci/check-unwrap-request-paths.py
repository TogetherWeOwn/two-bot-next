#!/usr/bin/env python3
"""HARD gate for request-path unwraps and ad hoc scratch schemas in Rust tests.

The request-path rules are defined by
``ast-grep-rules/no-unwrap-request-paths.yml`` (direct ``$X.unwrap()`` calls)
and ``ast-grep-rules/no-unwrap-request-paths-in-macros.yml`` (``unwrap``
inside macro token trees, which the base pattern cannot see because ast-grep
parses macro arguments as opaque ``token_tree``). Both share the request-path
file globs with test files/dirs ignored; inline ``#[cfg(test)]`` modules are
included. The schema rules cover Rust test files and inline tests outside
testsupport. Migration and schema-behavior SQL fixtures can be loaded from
SQL files. Six additional Rust advisories and their fixtures come from the
shared meta-only assets. The script runs ``ast-grep scan --json --warning``
and intersects all reported hits with
the lines the PR adds (``git diff -U0 base head``), so only newly added
findings fail. Existing unwrap hits are listed in ``docs/unwrap-backlog.md``.

HARD mode: a newly added unwrap or schema allocation in scope prints ``::error::``
annotations and the script exits 1. Findings from the six shared advisory
rules stay WARN-only (``::warning::``, exit still 0 when they are the only
fresh hits). A blind gate (missing binary, failed/empty scan, malformed
scanner output, or unreadable diff) fails closed instead of passing; only
malformed arguments exit non-zero for another reason.
"""

from __future__ import annotations

import argparse
from collections.abc import Iterator, Sequence
import re
import subprocess
import sys
from pathlib import Path
from typing import Literal, overload

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import (
    expect_list,
    expect_object,
    has_field,
    optional_value,
    parse_json,
    require_object,
)
sys.path.pop(0)

ROOT = Path(__file__).resolve().parents[2]
RULE_ID = "no-unwrap-request-paths"
MACRO_RULE_ID = "no-unwrap-request-paths-in-macros"
UNWRAP_RULE_IDS = frozenset({RULE_ID, MACRO_RULE_ID})
SCHEMA_RULE_IDS = frozenset({"rust-test-schema-allocation", "rust-inline-test-schema-allocation"})
ENFORCED_RULE_IDS = UNWRAP_RULE_IDS | SCHEMA_RULE_IDS
BACKLOG_NAME = "docs/unwrap-backlog.md"
MAX_ANNOTATIONS = 10

SQL_TRIVIA = (
    r'(?:\s|\\[nrt]|\\\r?\n'
    r'|--(?:[^\r\n\\]|\\[^\r\nn])*(?:\r?\n|\\n)'
    r'|/\*[^*]*(?:\*+[^*/][^*]*)*\*+/)'
)
SCHEMA_DDL = re.compile(
    rf'(?ix)(?:\A(?:r\#*)?"|;){SQL_TRIVIA}*(create){SQL_TRIVIA}+(schema)\b'
)


def schema_ddl_lines(literal: str, first_line: int) -> Iterator[int]:
    for match in SCHEMA_DDL.finditer(literal):
        start = first_line + literal.count("\n", 0, match.start(1))
        end = first_line + literal.count("\n", 0, match.start(2))
        yield start
        if end != start:
            yield end


@overload
def run_scan(
    ast_grep: str, all_rules: Literal[False] = False
) -> tuple[list[tuple[str, int]] | None, str]: ...


@overload
def run_scan(
    ast_grep: str, all_rules: Literal[True]
) -> tuple[list[tuple[str, str, int]] | None, str]: ...


def run_scan(
    ast_grep: str, all_rules: bool = False
) -> tuple[list[tuple[str, str, int]] | list[tuple[str, int]] | None, str]:
    try:
        proc = subprocess.run(
            [ast_grep, "scan", "--json", "--warning"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=300,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return None, f"ast-grep scan did not run: {exc}"
    if proc.returncode != 0:
        return None, f"ast-grep scan exited {proc.returncode}: {proc.stderr.strip()[:200]}"
    if not proc.stdout.strip():
        return None, "ast-grep scan output is empty"
    try:
        parsed = parse_json(proc.stdout)
    except (ValueError, RecursionError) as exc:
        return None, f"ast-grep scan output is not JSON: {exc}"
    try:
        findings = expect_list(parsed)
    except ValueError:
        return None, "ast-grep scan output has an invalid shape"
    all_hits: list[tuple[str, str, int]] = []
    enforced_hits: list[tuple[str, int]] = []
    for finding in findings:
        try:
            finding_obj = expect_object(finding)
        except ValueError:
            return None, "ast-grep scan contains an invalid finding"
        rule_id_raw = optional_value(finding_obj, "ruleId") if has_field(finding_obj, "ruleId") else RULE_ID
        if not isinstance(rule_id_raw, str) or not rule_id_raw:
            return None, "ast-grep scan contains an invalid finding"
        rule_id = rule_id_raw
        try:
            location = require_object(finding_obj, "range")
            start = require_object(location, "start")
        except ValueError:
            return None, "ast-grep scan contains an invalid finding location"
        line = optional_value(start, "line")
        path = optional_value(finding_obj, "file")
        if (not isinstance(path, str) or not path
                or isinstance(line, bool) or not isinstance(line, int) or line < 0):
            return None, "ast-grep scan contains an invalid finding"
        if not all_rules and rule_id not in ENFORCED_RULE_IDS:
            continue
        if rule_id in ENFORCED_RULE_IDS:
            try:
                end = require_object(location, "end")
            except ValueError:
                return None, "ast-grep scan contains an invalid finding location"
            end_line = optional_value(end, "line")
            if isinstance(end_line, bool) or not isinstance(end_line, int) or end_line < line:
                return None, "ast-grep scan contains an invalid finding location"
            if rule_id in SCHEMA_RULE_IDS:
                literal = optional_value(finding_obj, "text")
                if not isinstance(literal, str) or literal.count("\n") != end_line - line:
                    return None, "ast-grep scan contains an invalid schema literal"
                ddl_lines = list(schema_ddl_lines(literal, line + 1))
                if not ddl_lines:
                    return None, "ast-grep schema finding has no matching DDL"
                if all_rules:
                    all_hits.extend((rule_id, path, n) for n in ddl_lines)
                else:
                    enforced_hits.extend((path, n) for n in ddl_lines)
                continue
            line = end_line
        line += 1
        if all_rules:
            all_hits.append((rule_id, path, line))
        else:
            enforced_hits.append((path, line))
    return (all_hits if all_rules else enforced_hits), ""


def added_lines(base_ref: str, head_ref: str) -> tuple[set[tuple[str, int]] | None, str]:
    try:
        proc = subprocess.run(
            ["git", "-C", str(ROOT), "-c", "core.quotepath=false", "diff",
             "-U0", "--no-color", "-M", f"{base_ref}", f"{head_ref}", "--", "*.rs"],
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return None, f"git diff did not run: {exc}"
    if proc.returncode != 0:
        return None, f"git diff exited {proc.returncode}: {proc.stderr.strip()[:200]}"
    added: set[tuple[str, int]] = set()
    path: str | None = None
    new_line = 0
    in_hunk = False
    for raw in proc.stdout.splitlines():
        if raw.startswith("diff --git "):
            path, in_hunk = None, False
            continue
        if not in_hunk and raw.startswith("+++ "):
            # Git terminates the +++ header with a single TAB delimiter when
            # the path contains a space (see check-patch-coverage.py). Strip
            # exactly one trailing TAB so spaced names match the scanner's
            # exact repository-relative filename. A literal tab would arrive
            # C-escaped, and quoted/malformed headers still fail closed below.
            header = raw[:-1] if raw.endswith("\t") else raw
            if header == "+++ /dev/null":
                path = None
            elif header.startswith("+++ b/") and header[len("+++ b/"):]:
                path = header[len("+++ b/"):]
            else:
                return None, "git diff contains an unrecognized file path header"
            continue
        match = re.match(r"@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@", raw)
        if match:
            new_line = int(match.group(1))
            in_hunk = True
            continue
        if path is None or not in_hunk:
            continue
        if raw.startswith("+"):
            added.add((path, new_line))
            new_line += 1
        elif raw.startswith("-"):
            continue
        elif raw == r"\ No newline at end of file":
            continue
        elif raw.startswith(" "):
            new_line += 1
        else:
            return None, "git diff contains an unrecognized hunk line"
    return added, ""


def warn(message: str) -> None:
    print(f"::warning::{message}", flush=True)


def error(message: str) -> None:
    print(f"::error::{message}", flush=True)


class _CliArgs(argparse.Namespace):
    base_ref: str = "origin/main"
    head_ref: str = "HEAD"
    ast_grep: str = "ast-grep"


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-ref", default="origin/main")
    parser.add_argument("--head-ref", default="HEAD")
    parser.add_argument("--ast-grep", default="ast-grep")
    args = parser.parse_args(argv, namespace=_CliArgs())

    hits, scan_error = run_scan(args.ast_grep, all_rules=True)
    if hits is None:
        error(f"ast-grep HARD gate is blind ({scan_error}); failing closed")
        return 1
    unwrap_hits = [hit for hit in hits if hit[0] in UNWRAP_RULE_IDS]
    schema_hits = [hit for hit in hits if hit[0] in SCHEMA_RULE_IDS]
    print(f"unwrap request-path gate: {len(unwrap_hits)} enforced-scope hit(s)")
    print(f"test schema allocation gate: {len(schema_hits)} enforced-scope line hit(s)")
    print(f"ast-grep advisory gate: {len(hits) - len(unwrap_hits) - len(schema_hits)} other rule hit(s)")

    added, diff_error = added_lines(args.base_ref, args.head_ref)
    if added is None:
        error(f"ast-grep HARD gate could not read the diff ({diff_error}); failing closed")
        return 1

    fresh = sorted({hit for hit in hits if (hit[1], hit[2]) in added})
    if not fresh:
        print("ast-grep HARD gate: no added findings in scope")
        return 0
    unwrap_fresh = [hit for hit in fresh if hit[0] in UNWRAP_RULE_IDS]
    schema_fresh = [hit for hit in fresh if hit[0] in SCHEMA_RULE_IDS]
    for rule_id, path, line in fresh[:MAX_ANNOTATIONS]:
        if rule_id in UNWRAP_RULE_IDS:
            error(f"{path}:{line} adds .unwrap() in a request-path source file "
                  "(inline test modules are included)")
        elif rule_id in SCHEMA_RULE_IDS:
            error(f"{path}:{line} adds CREATE SCHEMA in a Rust test. "
                  "Use two_bot_testsupport::create_test_schema for scratch schemas.")
        else:
            warn(f"{path}:{line} matches ast-grep rule {rule_id}")
    if len(fresh) > MAX_ANNOTATIONS:
        (error if unwrap_fresh or schema_fresh else warn)(
            f"... and {len(fresh) - MAX_ANNOTATIONS} more new finding(s)")
    if unwrap_fresh:
        error(f"unwrap request-path gate: {len(unwrap_fresh)} added .unwrap() call(s) in scope "
              f"(existing backlog in {BACKLOG_NAME})")
    if schema_fresh:
        error(f"test schema allocation gate: {len(schema_fresh)} added CREATE SCHEMA line(s)")
    if unwrap_fresh or schema_fresh:
        return 1
    warn(f"ast-grep advisory gate: {len(fresh)} new finding(s) (WARN only)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
