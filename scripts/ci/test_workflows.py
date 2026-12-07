"""Offline workflow policy fixtures; never dispatch, deploy or probe staging."""

import ast
from contextlib import nullcontext
from copy import deepcopy
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import Mock, patch

import yaml

from runner_policy import (
    BENCHMARK_RUNNER, CHECK_HEAVY_PR_JOBS, CHECK_PR_GATES, IGNORED_DB_RUNTIME_RUNNER,
    IMAGE_SMOKE_RUNNER, PR_SIZE_GATE_RUNNER_INPUT, PUBLIC_RUNNER,
    RELEASE_READ_JOBS, RUST_TESTS_RUNNER, SUPPLY_CHAIN_PR_GATES, expected_runner,
)
from staging_pre_reaper_policy import PRE_REAPER, PRE_REAPER_QUEUE, dormant_pre_reaper_errors
from staging_soak_policy import (
    BEGIN_CHECKOUT as SOAK_BEGIN_CHECKOUT, PRODUCTION_GROUP, PRODUCTION_RELEASE_GROUP,
    SOAK as STAGING_SOAK, admitted_soak, soak_view,
)
from voice_measurement_policy import (
    CALLS as MEASUREMENT_CALLS, GUARDS as MEASUREMENT_GUARDS, STAGING_JOBS as MEASUREMENT_STAGING_JOBS,
    TARGET as MEASUREMENT_TARGET, WORKFLOW as MEASUREMENT, is_measurement_caller, measurement_queue,
)

ROOT = Path(__file__).resolve().parents[2]
# Cache-restore policy for every Rust lane (#2955): job-inputs decides it
# case-sensitively in the shell; restores consume only that output.
TRUSTED_CACHE_SCOPE = "needs.job-inputs.outputs.trusted-cache == 'true'"
# Single conjuncts a cache restore may add ahead of the trusted-scope guard.
CACHE_RESTORE_PREFIXES = (
    "needs.job-inputs.outputs.rust != 'false'",
    "github.job != 'coverage-archive-shard'",
)
_HISTORY_SPEC = importlib.util.spec_from_file_location(
    "synthetic_alert_history", ROOT / "scripts/synthetic_alert_history.py")
_HISTORY_MODULE = importlib.util.module_from_spec(_HISTORY_SPEC)
_TRACKER_SPEC = importlib.util.spec_from_file_location(
    "slow_burn_tracker", ROOT / "scripts/slow_burn_tracker.py")
_TRACKER_MODULE = importlib.util.module_from_spec(_TRACKER_SPEC)
with patch.object(sys, "path", [str(ROOT / "scripts"), *sys.path]):
    _HISTORY_SPEC.loader.exec_module(_HISTORY_MODULE)
    _TRACKER_SPEC.loader.exec_module(_TRACKER_MODULE)
ALERT_STEPS = _HISTORY_MODULE.ALERT_STEPS
DECIDE_STEPS = _HISTORY_MODULE.DECIDE_STEPS
JOB_NAMES = _HISTORY_MODULE.JOB_NAMES
PROBE_STEPS = _HISTORY_MODULE.PROBE_STEPS
STATIC_FALSE = "${{ false }}"
PR_SIZE_ORG_SHA = "649943c1ed8a1af8f8760e075f3923237dd72e50"
JOB_INVENTORY = {
    "build-predecessor.yml": {"build"},
    STAGING_SOAK: {"begin", "voice", "finish"},
    "deploy-production.yml": {"guard", "schema-gate", "roles-gate", "soak", "staging-soak-evidence", "recheck",
                              "promotion-skipped", "production", "release-plan", "release-prepare", "release-apply", "release-recover",
                              "release-reconcile", "capture-index"},
    "deploy-music-production.yml": {"guard", "staging", "production"},
    "deploy-music-staging.yml": {"qualify"},
    "test-site-sweep.yml": {"sweep", "sweep-db"},
    "release.yml": {"sbom-target", "release-sbom", "verify-sbom", "attach-sbom", "verdict"},
    "staging-migrate.yml": {"plan", "claim", "apply"},
    "production-statbot-backfill.yml": {"guard", "backfill"},
    # Manual read-only staging events read for the B2 soak; pinned shape below.
    "staging-events-read.yml": {"read"},
    # Manual read-only staging privacy verification read for one fixture
    # pair (six tables, guild alias); pinned shape below.
    "staging-privacy-verify-read.yml": {"read"},
    # Manual read-only staging event-store retention census (counts, digests
    # and timestamps only, log only); pinned shape below.
    "staging-retention-census.yml": {"census"},
    # Manual read-only staging fixture-scope census (counts, digests and one
    # observation timestamp only, log only); pinned shape below.
    "staging-fixture-census.yml": {"fixture-census"},
    "staging-recovery-capture.yml": {"capture"},
    # Manual read-only authenticated MCP prove-out (TOG-23456); pinned shape below.
    "staging-mcp-proveout.yml": {"proveout"},
    "staging-voice-move.yml": {"verify-lease"},
    # Manual Web Jobs receiver qualification; pinned to its reviewed fixture.
    "staging-web-jobs-qualify.yml": {"qualify"},
    "staging-automod-preview.yml": {"dry-run"},
    PRE_REAPER: {"sweep"},
    # Manual read-only staging ownership status read; pinned shape below.
    "staging-ownership-status.yml": {"status", "inventory"},
    "staging-ownership-reconcile.yml": {"reconcile"},
    "production-ownership-status.yml": {"guard", "status"},
    # Live staging voice synthetic (docs/voice-synthetic.md); pinned shape below.
    "voice-synthetic.yml": {"staging-window", "synthetic", "staging-use-release", "rerun-refusal"},
    MEASUREMENT: set(MEASUREMENT_GUARDS),
    # Five-minute user-flow synthetic (docs/synthetic-user-flow.md): staging
    # health-contract plus passive production probes; pinned shape below.
    "synthetic-user-flow.yml": {"staging", "prod-passive"},
    # Creator-join slow-burn card filer
    # (docs/runbook.md#alert-voice-join-slow-burn): live staging `tracker`
    # plus the environment-free `fixture` proof job; pinned shape below.
    "slow-burn-tracker.yml": {"tracker", "fixture"},
    # The required gate measures and labels in one job. The weekly tally
    # remains a separate read-only reusable call.
    "pr-size.yml": {"pr-size-weekly"},
}
# Reusable-workflow calls are allowed only to these non-deploy workflows.
# TOG-10893 registers the read-only sbom.yml calls alongside the benchmark one.
REUSABLE_CALLS = {("nightly.yml", "pipeline-benchmark"): "./.github/workflows/pipeline-benchmark.yml",
                   ("deploy-production.yml", "soak"): "./.github/workflows/staging-soak.yml",
                   ("deploy-production.yml", "release-recover"): "./.github/workflows/deploy-production-recovery.yml",
                   ("deploy-production.yml", "release-reconcile"): "./.github/workflows/deploy-production-interrupted.yml",
                   (STAGING_SOAK, "voice"): "./.github/workflows/voice-synthetic.yml",
                   ("check.yml", "supply-chain"): "./.github/workflows/sbom.yml",
                   ("release.yml", "release-sbom"): "./.github/workflows/sbom.yml",
                   # After every staging deploy; its failure fails deploy-staging (promotion gate).
                   ("deploy-staging.yml", "voice-synthetic"): "./.github/workflows/voice-synthetic.yml",
                   **{(MEASUREMENT, job): MEASUREMENT_TARGET for job in MEASUREMENT_CALLS},
                   # After every staging deploy; its failure fails deploy-staging (promotion gate).
                   ("deploy-staging.yml", "help-embed-synthetic"): "./.github/workflows/help-embed-synthetic.yml",
                   # SDLC separation gate: org reusable, warn mode, pinned SHA.
                   ("test-guard.yml", "test-guard"): "TogetherWeOwn/.github/.github/workflows/test-guard.yml@8059ac2b121b63443db656b1e10e927b8af8133c",
                   # Read-only shadow engine, pinned to the published central merge commit.
                   ("review-rules.yml", "review-rules"): "TogetherWeOwn/.github/.github/workflows/review-rules.yml@8059ac2b121b63443db656b1e10e927b8af8133c",
                   # SDLC 2.3 CI speed pilot, promoted: required check.yml
                   # caller to the shared nextest lane (local path until
                   # the central move).
                   ("check.yml", "nextest"): "./.github/workflows/reusable-rust-nextest.yml",
                   # Both PR-size reusables use the same reviewed org squash.
                   ("supply-chain.yml", "pr-size-gate"): f"TogetherWeOwn/.github/.github/workflows/pr-size-gate.yml@{PR_SIZE_ORG_SHA}",
                   ("pr-size.yml", "pr-size-weekly"): f"TogetherWeOwn/.github/.github/workflows/pr-size-weekly.yml@{PR_SIZE_ORG_SHA}"}
# The combined job runs on PR events and numbered manual dispatches. The
# weekly tally runs on schedule and blank dispatches.
PR_SIZE_JOB_IF = "github.event.pull_request.number || github.event_name == 'workflow_dispatch'"
PR_SIZE_IF_CONDITIONS = {("supply-chain.yml", "pr-size-gate"): PR_SIZE_JOB_IF}
PR_SIZE_GATE_INPUTS = {
    "runs-on": PR_SIZE_GATE_RUNNER_INPUT,
    "pr-number": "${{ inputs.pr_number || '' }}",
    "advisory-label": "true",
    "exclude-extra": "migrations.lock",
}
# Negative fixture only: even a public-first route retains dormant source paths.
LEGACY_ROUTED_RUNNER = (
    "${{{{ fromJSON((!github.event.repository.private && '[\"ubuntu-latest\"]') || "
    "(contains(fromJSON(vars.CI_OVERFLOW_JOBS || '[]'), '{job}') && "
    "contains(fromJSON(vars.CI_OVERFLOW_EVENTS || '[]'), github.event_name) && "
    "vars.CI_OVERFLOW_RUNNER) || '[\"self-hosted\",\"two-selfhosted\"]') }}}}"
)
# One canonical staging lifecycle lock. deploy-staging holds it for the whole
# workflow window; every standalone staging consumer and drill holds it exactly
# once; reusable callees run on a provably disjoint group when called.
STAGING_LIFECYCLE_GROUP = "staging-lifecycle"
STAGING_USE_INPUTS = ("staging_use_expires_at", "staging_use_sha", "staging_use_deployment")
STAGING_CHECKOUT_USES = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"
STAGING_SETUP_NODE_USES = "actions/setup-node@949feb2413d6458794dcd2491c4babbbce0c15c1"
STAGING_USE_RECEIPT = "${{ runner.temp }}/staging-use.jsonl"
STAGING_USE_RELEASE_RECEIPT = "${{ runner.temp }}/staging-use-release.jsonl"
STAGING_UPLOAD_USES = "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9"
STAGING_TOOLING_STEPS = [
    {"uses": STAGING_CHECKOUT_USES,
     "with": {"ref": "${{ github.sha }}", "persist-credentials": "false", "fetch-depth": "1"}},
    {"uses": STAGING_SETUP_NODE_USES,
     "with": {"node-version": "22", "package-manager-cache": "false"}},
]


def staging_receipt_upload(kind, phase, receipt):
    """The always() receipt artifact: retained 14 days, a missing receipt is an error."""
    return {"if": "always()", "uses": STAGING_UPLOAD_USES,
            "with": {"name": f"staging-use-{kind}-{phase}-${{{{ github.run_id }}}}-${{{{ github.run_attempt }}}}",
                     "path": receipt, "if-no-files-found": "error", "retention-days": "14"}}
STAGING_CONTROL_ENV = {
    "STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}",
    "OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}",
}
STAGING_CALLEE_GROUPS = {
    "voice-synthetic.yml": "${{ (inputs.deploy_staging_call || inputs.staging_use_expires_at != '') && "
                           "format('staging-voice-consumer-{0}', github.run_id) || 'staging-lifecycle' }}",
    "help-embed-synthetic.yml": "${{ (inputs.deploy_staging_call || inputs.staging_use_expires_at != '') && "
                                "format('staging-help-consumer-{0}', github.run_id) || 'staging-lifecycle' }}",
}
DEPLOY_MARKERS = (
    "cloudflare/wrangler-action", "wrangler deploy", "wrangler publish",
    "cloudflare_api_token", "staging_worker_url", "production_worker_url", "/health", "/readyz",
)
# Canonical parsed graph for the protected recovery callee. This pins the
# caller guard, Environment split, exact commands, permissions, and handoffs.
# The TWO Music deploy route (docs/production-deploy.md, "TWO Music"): any
# edit is a reviewed policy change; its invariants are asserted separately.
# The staging-only qualification upload (deploy-music-staging.yml) is pinned the same way.
MUSIC_GRAPHS = {
    "deploy-music-production.yml": "bc41444e38fa1be12a4e498f222445c28c7dbc664ceb5e14b8c48af84198e17b",
    "deploy-music-staging.yml": "e67e61981b7e62e8107745d19a36dd46069e9931cffda63cc129286dd304efe9",
}
PRODUCTION_RECOVERY_GRAPH = "21e0c934d0cb40745d6753f336080b8e91f1f5497b83410906883d5c5f5371f1"
PRODUCTION_INTERRUPTED_GRAPH = "e1d6eaeb8149e6a183834eff3a26e19b9aca0434feb9942fddc2a1e356e5e53d"
PRODUCTION_RECOVERY_CALL_JOBS = ("release-recover", "release-reconcile")
PRODUCTION_RECOVERY_SECRET_BINDINGS = {
    secret: f"${{{{ secrets.{secret} }}}}" for secret in (
        "CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_API_TOKEN", "PRODUCTION_OWNERSHIP_CONTROL_TOKEN",
        "TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL",
    )
}


class UniqueKeyLoader(yaml.BaseLoader):
    def construct_mapping(self, node, deep=False):
        mapping = {}
        for key_node, value_node in node.value:
            key = self.construct_object(key_node, deep=deep)
            if key in mapping:
                raise ValueError(f"duplicate workflow key: {key}")
            mapping[key] = self.construct_object(value_node, deep=deep)
        return mapping


def load_workflows():
    return {path.name: yaml.load(path.read_text(), Loader=UniqueKeyLoader)
            for path in (ROOT / ".github/workflows").glob("*.y*ml")}


def runner_allowed(job_id, runs_on):
    # Job ids remain at call sites for per-job diagnostics; no indirect selector is allowed.
    return runs_on == PUBLIC_RUNNER


def shell_logical_lines(script):
    """Join backslash continuations so each shell command is one line."""
    lines, pending = [], ""
    for raw_line in script.splitlines():
        stripped = raw_line.strip()
        pending = f"{pending} {stripped}".strip() if pending else stripped
        if stripped.endswith("\\"):
            pending = pending[:-1].strip()
            continue
        lines.append(pending)
        pending = ""
    if pending:
        lines.append(pending)
    return lines


# An `#[ignore ...]` line, further attributes or trivia, then the fn it marks.
# A single regex with a block-comment alternative inside `(?:...)*` backtracks
# exponentially (CodeQL `py/polynomial-regular-expression-used-on-uncontrolled-data`);
# scan forward with string ops instead so each byte is visited once.
IGNORE_MARK = re.compile(r"^[ \t]*#\[ignore\b", re.MULTILINE)


def _skip_trivia(text, pos):
    """Skip whitespace, line/block comments and `#[...]` lines from `pos`."""
    end = len(text)
    while pos < end:
        char = text[pos]
        if char.isspace():
            pos += 1
            continue
        if text.startswith("//", pos):
            newline = text.find("\n", pos + 2)
            if newline == -1:
                return end
            pos = newline + 1
            continue
        if text.startswith("/*", pos):
            close = text.find("*/", pos + 2)
            if close == -1:
                return end
            pos = close + 2
            continue
        if text.startswith("#[", pos):
            newline = text.find("\n", pos)
            if newline == -1:
                return end
            pos = newline + 1
            continue
        return pos
    return pos


def _match_fn_name(text, pos):
    """The fn name at `pos`, allowing an `async` prefix on the same line."""
    end = len(text)
    if text.startswith("async", pos) and pos + 5 < end and text[pos + 5] in " \t":
        pos += 5
        while pos < end and text[pos] in " \t":
            pos += 1
    if not text.startswith("fn", pos):
        return None
    pos += 2
    if pos >= end or text[pos] not in " \t":
        return None
    while pos < end and text[pos] in " \t":
        pos += 1
    if pos >= end or not (text[pos].isalpha() or text[pos] == "_"):
        return None
    start = pos
    pos += 1
    while pos < end and (text[pos].isalnum() or text[pos] == "_"):
        pos += 1
    return text[start:pos]


def ignored_test_names(suite):
    """Find ignored test fns, refusing any ignore mark the scanner cannot map."""
    [path] = ROOT.glob(f"crates/*/tests/{suite}.rs")
    text = path.read_text(encoding="utf-8")
    marks = list(IGNORE_MARK.finditer(text))
    names = []
    for mark in marks:
        line_end = text.find("\n", mark.end())
        if line_end == -1:
            continue
        name = _match_fn_name(text, _skip_trivia(text, line_end + 1))
        if name is not None:
            names.append(name)
    # This is a source-style scanner, not a Rust parser. Unsupported syntax
    # must fail policy validation, never silently shrink the sweep's skip set.
    if len(names) != len(marks):
        raise ValueError(
            f"{path.name}: discovered {len(names)} of {len(marks)} ignored test functions; "
            "extend the scanner for the unsupported declaration",
        )
    return names


def tokio_test_names(text):
    """Collect each Tokio test through intervening trivia, or fail closed.

    Like ignored_test_names this is a source-style scanner, not a Rust parser.
    Every attribute mark must resolve, and every `tokio::test` token must be
    consumed by exactly one mark; imported, renamed, cfg_attr or
    macro-generated spellings the mark regex cannot see fail validation
    instead of silently shrinking the skip set while other ordinary
    declarations still match.
    """
    marks = list(re.finditer(r"^[ \t]*#\[(?:::)?tokio::test\b", text, re.MULTILINE))
    tokens = re.findall(r"(?<!\w)tokio::test\b", text)
    names = []
    for mark in marks:
        line_end = text.find("\n", mark.end())
        name = None if line_end == -1 else _match_fn_name(text, _skip_trivia(text, line_end + 1))
        if name is not None:
            names.append(name)
    if (
        not marks
        or len(tokens) != len(marks)
        or len(names) != len(marks)
        or len(set(names)) != len(names)
    ):
        raise ValueError(
            f"found {len(tokens)} tokio::test tokens and {len(marks)} marks "
            f"for {len(names)} unique Tokio test functions; "
            "extend the scanner for the unsupported declaration",
        )
    # The token census cannot see crate aliases or grouped/glob imports.
    # This fixture paths Tokio fully: reject any use/extern item mentioning
    # tokio, including visibility-qualified and nested use trees. Scan from
    # the keyword, not the start of a line. Opaque import syntax also refuses
    # validation: a comment/literal semicolon must not truncate the item and
    # hide a Tokio rename. Like the census above this deliberately scans raw
    # source and may reject prose; extend the scanner rather than waive it.
    for keyword in re.finditer(r"(?<![\w$])(?:use|extern)\b", text):
        stop = text.find(";", keyword.end())
        item = text[keyword.end():] if stop == -1 else text[keyword.end():stop]
        if re.search(r"\btokio\b|[/\"']", item):
            raise ValueError(
                "unsupported Tokio import or opaque import syntax; "
                "path Tokio fully so every test attribute stays visible",
            )
    # Supported macro source is deliberately small: no local definitions
    # (including nested/raw-identifier forms), macro imports or opaque item/
    # source generators. Only these bare standard expression macros are used
    # by the fixture. Do not try to expand arbitrary Rust with this scanner.
    # Scan raw words so trivia, metavariables and repetitions cannot hide a
    # definition; prose/literals may conservatively refuse validation too.
    expression_macros = r"assert|assert_eq|assert_ne|eprintln|format|vec"
    macro_error = (
        "unsupported macro source; keep fixtures as direct Tokio test functions "
        "and use only bare standard expression macros, or extend the scanner"
    )
    if re.search(r"\b(?:macro_rules|macro|macro_use)\b", text):
        raise ValueError(macro_error)
    for keyword in re.finditer(r"\buse\b", text):
        stop = text.find(";", keyword.end())
        item = text[keyword.end():] if stop == -1 else text[keyword.end():stop]
        # A glob or renamed import could shadow an allowed expression macro.
        if re.search(rf"\b(?:{expression_macros})\b|\*", item):
            raise ValueError(macro_error)
    for bang in re.finditer(r"!\s*(?:[({\[]|/\*|//)", text):
        prefix = text[:bang.start()]
        if prefix.rsplit("\n", 1)[-1].lstrip().startswith("//"):
            continue  # Inner doc comments (`//!`) are not macro invocations.
        name = re.search(rf"\b(?:{expression_macros})\s*$", prefix)
        before = "" if name is None else prefix[:name.start()].rstrip()
        # Require a bare name after an expression/statement separator. Refuse
        # qualified/raw/Unicode-suffixed names and comment-obscured paths or
        # delimiters rather than normalizing them into an allowed spelling.
        # include! and imported item macros are opaque even without Tokio text.
        if (name is None or (before and before[-1] not in "([{=,;}")
                or "//" in before.rsplit("\n", 1)[-1]
                or bang.group().rstrip().endswith(("/*", "//"))):
            raise ValueError(macro_error)
    return names


def skip_blocks_test(skip, name):
    """Whether a cargo `--skip` token blocks a bare test fn `name`.

    Cargo matches `--skip` as a substring of the full test path (for
    example `database::my_test`), but the sweep policy only knows the
    bare fn name. A module-qualified token never occurs in the bare
    name, so compare its last `::` segment instead. This over-blocks
    when the module part would not match, which fails closed.
    """
    return skip.rsplit("::", 1)[-1] in name


# Quarantined red backfill acceptance (TOG-34944): 15 ignored tests that run
# in NO lane — skipped in the check.yml coverage sweep, the check.yml store
# lane and the nightly sweep — because their builders have not landed yet.
# Each entry maps the test fn to the build card tracking it. Shrink-only: a
# builder PR removes the "quarantined red" marker (keeping the DB ignore),
# un-skips its family in all three lanes AND ratchets this pin down in the
# same PR. Growth fails closed; see backfill_quarantine_errors.
BACKFILL_QUARANTINE = {
    # Audit-log family: TOG-22948 lands the fetcher + backfill_audit_entries.
    "audit_log_pagination_limit_1_to_100_before_after_covers_45d_window": "TOG-22948",
    "audit_log_requests_ride_rate_limit_client_never_direct_rest": "TOG-22948",
    "audit_cursor_persists_per_window_and_resumes_mid_window": "TOG-22948",
    "audit_rows_hold_ids_timestamps_enums_only": "TOG-22948",
    "audit_429_retry_after_pauses_without_losing_place": "TOG-22948",
    # Event-users/reactions/pins family: TOG-22951 lands the three fetchers.
    "event_users_paginate_through_rate_limit_client_with_max_100": "TOG-22951",
    "reaction_users_paginate_through_rate_limit_client": "TOG-22951",
    "pins_list_through_rate_limit_client_persists_metadata_only": "TOG-22951",
    "blocklisted_users_skipped_for_per_user_rows_while_aggregates_keep_counting": "TOG-22951",
    "persisted_rows_hold_ids_timestamps_enums_only": "TOG-22951",
    "resume_continues_from_persisted_cursors_per_family": "TOG-22951",
    # Bans/invites/onboarding family: TOG-22952 lands the family fetchers.
    "bans_fetch_applies_blocklist_and_counts_everyone": "TOG-22952",
    "invite_rows_hold_metadata_only": "TOG-22952",
    "onboarding_rows_hold_ids_enums_metadata_only": "TOG-22952",
    "bans_invites_onboarding_resume_continues_from_persisted_cursors": "TOG-22952",
}
BACKFILL_QUARANTINE_SUITES = (
    "backfill_audit_log",
    "backfill_bans_invites_onboarding",
    "backfill_event_users_reactions_pins",
)


def ignored_test_reasons(suite):
    """Map ignored test fns to their ignore-mark source line.

    Same discovery as ignored_test_names, but keeps the `#[ignore ...]`
    line so the quarantine tripwire can require a tracking ref in it.
    Unsupported syntax fails closed exactly like ignored_test_names.
    """
    [path] = ROOT.glob(f"crates/*/tests/{suite}.rs")
    text = path.read_text(encoding="utf-8")
    marks = list(IGNORE_MARK.finditer(text))
    reasons = {}
    for mark in marks:
        line_end = text.find("\n", mark.end())
        if line_end == -1:
            continue
        name = _match_fn_name(text, _skip_trivia(text, line_end + 1))
        if name is not None:
            line_start = text.rfind("\n", 0, mark.start()) + 1
            reasons[name] = text[line_start:line_end]
    if len(reasons) != len(marks):
        raise ValueError(
            f"{path.name}: discovered {len(reasons)} of {len(marks)} ignored test functions; "
            "extend the scanner for the unsupported declaration",
        )
    return reasons


def backfill_quarantine_members(reasons):
    """Select explicit quarantine markers, not passing tests' DB opt-ins."""
    return {name: reason for name, reason in reasons.items() if "quarantined red" in reason}


def backfill_quarantine_errors(pinned, current):
    """Shrink-only tripwire for the quarantined red backfill tests.

    `pinned` maps test fn -> tracking ref (BACKFILL_QUARANTINE); `current`
    maps test fn -> ignore-mark line, derived from the suite sources.
    Only reasons marked "quarantined red" are quarantine members. A fixed
    test can retain its plain DB ignore while leaving quarantine.
    Growth is blocked outright; shrinkage must ratchet the pin down in the
    same PR; every surviving member must carry its tracking ref in its
    ignore reason. Returns a list of error strings (empty when clean).
    """
    current = backfill_quarantine_members(current)
    errors = []
    for name in sorted(set(current) - set(pinned)):
        errors.append(
            f"{name}: quarantine grew; blocked: fix the test or quarantine it "
            "with a tracking ref in BACKFILL_QUARANTINE",
        )
    removed = sorted(set(pinned) - set(current))
    if removed:
        errors.append(
            "quarantine shrank (good): ratchet BACKFILL_QUARANTINE down to "
            f"{sorted(set(pinned) & set(current))} in this PR "
            f"(fixed: {', '.join(removed)})",
        )
    for name in sorted(set(pinned) & set(current)):
        if pinned[name] not in current[name]:
            errors.append(
                f"{name}: ignore reason must carry tracking ref {pinned[name]}",
            )
    return errors


def filter_pattern_matches(pattern, path):
    """GitHub path-filter semantics: anchored at the root, `*` stops at `/`, `**` does not."""
    regex, i = "", 0
    while i < len(pattern):
        if pattern.startswith("**", i):
            regex, i = regex + ".*", i + 2
        elif pattern[i] == "*":
            regex, i = regex + "[^/]*", i + 1
        elif pattern[i] == "?":
            regex, i = regex + "[^/]", i + 1
        else:
            regex, i = regex + re.escape(pattern[i]), i + 1
    return re.fullmatch(regex, path) is not None


def staging_dispatch_errors(workflow):
    """Only workflow_dispatch can start staging, with validated inputs.

    `release_fence` exists on main (TOG-11143) so post-handoff release of an
    uninitialized/parked singleton is explicit and auditable; it defaults to
    false and the deploy job itself runs unconditionally (TOG-12856).
    `inject_gateway_failure` is the staging rollback-drill switch: also an
    opt-in boolean defaulting to false, readable only through the pinned
    dispatch-only expression in staging_gateway_injection_errors.
    `inject_error_rate_spike` is the error-rate rollback-drill switch with
    the same shape, readable only through the pinned dispatch-only
    expression in staging_error_rate_gate_errors. `inject_voice_stall` and
    `inject_unpaired_disconnect` are the remediation-drill switches with the
    same shape, readable only through the pinned dispatch-only expressions
    in staging_fault_injection_errors. `sha` pins the deployed commit for
    arm/disarm at one exact revision: an optional string, empty by default
    (empty deploys the workflow head), readable only through the pinned
    dispatch-or-head expression in staging_pinned_sha_errors. The explicit
    `recover_prior_sha` switch defaults to false. A nonempty `reviewed_plan`
    separately opts in to reviewed-source qualification. Anything else
    in the dispatch block (an arming switch, a deploy flag, a default of
    true) is an unreviewed deploy route outside the pinned shape.
    """
    name = "deploy-staging.yml"
    errors = []
    on = workflow.get("on")
    if not isinstance(on, dict) or set(on) != {"workflow_dispatch"}:
        return [f"{name}: workflow_dispatch must be the only trigger"]
    dispatch = on["workflow_dispatch"]
    inputs = dispatch.get("inputs") if isinstance(dispatch, dict) and set(dispatch) == {"inputs"} else None
    expected_booleans = {"release_fence", "inject_gateway_failure", "inject_error_rate_spike",
                         "inject_voice_stall", "inject_unpaired_disconnect", "recover_prior_sha", "verify_automod_preview"}
    expected = expected_booleans | {"sha", "recovery_mode", "recovery_pair", "reviewed_plan"}
    if not isinstance(inputs, dict) or set(inputs) != expected:
        return [f"{name}: workflow_dispatch inputs must match the reviewed set"]
    for input_name in expected_booleans:
        spec = inputs[input_name]
        if (not isinstance(spec, dict) or set(spec) != {"description", "type", "default"}
                or spec.get("type") != "boolean" or spec.get("default") not in (False, "false")):
            errors.append(f"{name}: {input_name} must be an opt-in boolean defaulting to false")
    sha = inputs["sha"]
    if (not isinstance(sha, dict) or set(sha) != {"description", "required", "type", "default"}
            or sha.get("type") != "string" or str(sha.get("required")).lower() != "false"
            or sha.get("default") != ""):
        errors.append(f"{name}: sha must be an optional string defaulting to empty "
                      "(empty deploys the workflow head)")
    plan = inputs["reviewed_plan"]
    if (not isinstance(plan, dict) or set(plan) != {"description", "required", "type", "default"}
            or plan.get("type") != "string" or str(plan.get("required")).lower() != "false"
            or plan.get("default") != ""):
        errors.append(f"{name}: reviewed plan must be an optional string defaulting to empty")
    mode, pair = inputs["recovery_mode"], inputs["recovery_pair"]
    if (not isinstance(mode, dict) or mode.get("type") != "choice" or mode.get("default") != "standard"
            or mode.get("options") != ["standard", "bootstrap", "verified"]):
        errors.append(f"{name}: recovery_mode must opt in to bootstrap or verified recovery")
    if (not isinstance(pair, dict) or pair.get("type") != "string" or pair.get("required") != "false"
            or "default" in pair):
        errors.append(f"{name}: recovery_pair must be an optional string without a default")
    return errors


INJECTION_EXPRESSION = "${{ github.event_name == 'workflow_dispatch' && inputs.inject_gateway_failure && 'true' || 'false' }}"
INJECTION_MARKERS = (
    "inject_gateway_failure", "INJECT_GATEWAY_FAILURE",
    "TWO_GATEWAY_READINESS_FAIL_INJECTION", "--inject-gateway-failure",
)
FAULT_EXPRESSIONS = {
    "INJECT_VOICE_STALL": "${{ github.event_name == 'workflow_dispatch' && inputs.inject_voice_stall && 'true' || 'false' }}",
    "INJECT_UNPAIRED_DISCONNECT": "${{ github.event_name == 'workflow_dispatch' && inputs.inject_unpaired_disconnect && 'true' || 'false' }}",
}
FAULT_MARKERS = (
    "inject_voice_stall", "INJECT_VOICE_STALL",
    "TWO_VOICE_STALL_FAULT_INJECTION", "--inject-voice-stall",
    "inject_unpaired_disconnect", "INJECT_UNPAIRED_DISCONNECT",
    "TWO_GATEWAY_UNPAIRED_FAULT_INJECTION", "--inject-unpaired-disconnect",
)
# Pinned-SHA arm/disarm: a dispatch names its exact commit, anything else
# deploys the workflow head. Every checkout ref and every SHA-step env in
# deploy-staging must use exactly this expression.
DEPLOY_SHA_EXPRESSION = "${{ github.event_name == 'workflow_dispatch' && inputs.sha || github.sha }}"
# Soak-hold bindings: the Operator-owned repo variable holding the ISO-8601
# UTC deadline, event name and dispatch-only rehearsal flag. Explicit arm/disarm
# dispatches bypass the hold; automatic error-gate proofs never do.
SOAK_HOLD_ENV = {"HOLD_UNTIL": "${{ vars.STAGING_SOAK_HOLD_UNTIL }}",
                 "EVENT": "${{ github.event_name }}",
                 "REHEARSAL": "${{ github.event_name == 'workflow_dispatch' && inputs.inject_error_rate_spike && 'true' || 'false' }}"}
REHEARSAL_RUN_NAME = (
    "${{ inputs.reviewed_plan && format('reviewed staging source {0}', inputs.sha) || "
    "(github.event_name == 'workflow_dispatch' && inputs.inject_error_rate_spike && 'staging rollback proof') || github.workflow }}"
)
ROLLBACK_REHEARSAL_PREPARE = (
    "${{ github.event_name == 'workflow_dispatch' && inputs.recover_prior_sha && inputs.inject_error_rate_spike }}"
)


def staging_gateway_injection_errors(workflows):
    """The drill injection is dispatch-only, staging-only plumbing.

    Exactly one expression in exactly one staging step may read the input,
    it must also require `workflow_dispatch` (a push never carries inputs,
    and the guard makes that structural rather than implied), and the step
    may only hand the prepare flag to the generated staging deploy config.
    Every other workflow — deploy-production above all — must not mention
    the switch at all, so no route can forward it to production.
    """
    errors = []
    for name, workflow in workflows.items():
        if name == "deploy-staging.yml":
            continue
        text = str(workflow)
        for marker in INJECTION_MARKERS:
            if marker in text:
                errors.append(f"{name}: gateway-failure injection marker {marker} outside deploy-staging")
    staging = workflows.get("deploy-staging.yml") or {}
    text = str(staging)
    if text.count("inputs.inject_gateway_failure") != 1:
        errors.append("deploy-staging.yml: inject_gateway_failure must be read exactly once")
    steps = ((staging.get("jobs") or {}).get("deploy") or {}).get("steps") or []
    armed = [step for step in steps
             if isinstance(step, dict) and "INJECT_GATEWAY_FAILURE" in str(step)]
    if len(armed) != 1:
        errors.append("deploy-staging.yml: exactly one deploy step may carry the injection switch")
        return errors
    step = armed[0]
    env = step.get("env") or {}
    if env.get("INJECT_GATEWAY_FAILURE") != INJECTION_EXPRESSION:
        errors.append("deploy-staging.yml: injection must use the pinned dispatch-only expression")
    run = str(step.get("run") or "")
    for needle in ("staging_rollout.py prepare", "--inject-gateway-failure",
                   '[ "$INJECT_GATEWAY_FAILURE" = "true" ]'):
        if run.count(needle) != 1:
            errors.append(f"deploy-staging.yml: injection step must contain exactly one {needle}")
    return errors


ERROR_RATE_EXPRESSION = "${{ github.event_name == 'workflow_dispatch' && inputs.inject_error_rate_spike && 'true' || 'false' }}"
ERROR_RATE_GATE_SCRIPT = "promotion-error-gate.mjs"
ERROR_RATE_MARKERS = (
    "inject_error_rate_spike", "INJECT_ERROR_RATE_SPIKE",
    ERROR_RATE_GATE_SCRIPT, "error-rate-gate.json",
)


def production_error_rate_gate_errors(workflow, name="deploy-production.yml"):
    """The production error-rate gate scrapes live production, never a rehearsal.

    Failure injection has no production input, guard binding or runtime path.
    An exact input allowlist also refuses newly named fault switches, not just
    the retired switch. No production step carries a drill switch or a
    rehearsal flag. The error_rate_gate step scrapes live production
    /ops/metrics and fails the stage so auto-rollback runs. The scrape token
    is the production binding only; the staging token must never appear.
    Reviewed tooling runs from the workflow commit (../tooling), never the
    guarded SHA.
    """
    errors = []
    inputs = (((workflow.get("on") or {}).get("workflow_dispatch") or {}).get("inputs") or {})
    if set(inputs) != {"sha", "rollback", "image", "allow_unstaged", "takeover", "cutover_hold",
                       "release_plan_run_id", "release_pins", "release_recovery_run_id", "enable_event_social",
                       "enable_statbot_capture", "statbot_budget_run_id"}:
        errors.append(f"{name}: production inputs must contain only the reviewed deploy/restore controls")
    jobs = workflow.get("jobs", {}) or {}
    steps = ((jobs.get("production") or {}).get("steps") or [])
    for marker in ("inject_error_rate_spike", "inject_gateway_failure", "--rehearsal-firing",
                   "rehearsal", "fault_injection", "fail_injection"):
        if marker in str(workflow).lower():
            errors.append(f"{name}: workflow must never carry the drill marker {marker}")
    gates = [step for step in steps if isinstance(step, dict) and step.get("id") == "error_rate_gate"]
    if len(gates) != 1:
        errors.append(f"{name}: exactly one production step must be the error_rate_gate")
        return errors
    step = gates[0]
    # After a rollback restore there is no snapshot to roll back to: the
    # gate must not fail the recovery run red with no action possible.
    if step.get("if") != "env.MODE == 'deploy'":
        errors.append(f"{name}: error_rate_gate must run in deploy mode only")
    env = step.get("env") or {}
    if env.get("METRICS_SCRAPE_TOKEN") != "${{ secrets.PRODUCTION_METRICS_SCRAPE_TOKEN }}":
        errors.append(f"{name}: error_rate_gate must bind the production scrape token by name")
    if env.get("PRODUCTION_URL") != "${{ vars.PRODUCTION_WORKER_URL }}":
        errors.append(f"{name}: error_rate_gate must read the production Worker URL from vars")
    run = str(step.get("run") or "")
    for needle in ("../tooling/wrangler/scripts/promotion-error-gate.mjs", "--metrics-url", "--evidence",
                   "--sha", "--user-agent"):
        if run.count(needle) != 1:
            errors.append(f"{name}: error_rate_gate step must contain exactly one {needle}")
    # Recovery is in this same job: no dispatch, reusable job or reviewer hop.
    by_id = {item.get("id"): item for item in steps}
    snapshot = by_id.get("snapshot", {})
    deploy = by_id.get("deploy", {})
    rollback = by_id.get("auto_rollback", {})
    gate = by_id.get("gate", {})
    if not all((snapshot, deploy, rollback, gate)):
        errors.append(f"{name}: production must retain snapshot, deploy, gate and auto_rollback")
    else:
        if not (steps.index(snapshot) < steps.index(deploy) < steps.index(gate)
                < steps.index(step) < steps.index(rollback)):
            errors.append(f"{name}: snapshot must precede deploy and both gates must precede rollback")
    if rollback.get("if") != ("failure() && env.MODE == 'deploy' && env.TAKEOVER == 'true' "
                              "&& steps.deploy.outcome == 'success' && steps.snapshot.outcome == 'success' "
                              "&& inputs.release_plan_run_id == ''"):
        errors.append(f"{name}: auto_rollback must retain the failure/deploy/takeover/snapshot chain")
    restore = str(rollback.get("run") or "")
    for required in ("../tooling/scripts/worker_container_rollback.py rollback",
                     "--variant production", '--snapshot "$RUNNER_TEMP/production-rollback-snapshot.json"',
                     '--evidence "$RUNNER_TEMP/production-auto-rollback-evidence.json"'):
        if required not in restore:
            errors.append(f"{name}: auto_rollback must restore the pre-deploy receipt: {required}")
    if ("uses" in rollback or "workflow run" in restore or "dispatch" in restore
            or "worker_container_rollback.py snapshot" not in str(snapshot.get("run") or "")):
        errors.append(f"{name}: auto_rollback must restore the local snapshot without dispatch")
    if "continue-on-error" in (jobs.get("production") or {}) or any(
            "continue-on-error" in item for item in (snapshot, deploy, gate, step, rollback)):
        errors.append(f"{name}: failure must stay red after recovery; never continue-on-error")
    # The evidence filename appears exactly twice: the --evidence write path
    # and the read-back print, which must name the same file.
    if run.count("production-error-rate-gate.json") != 2:
        errors.append(f"{name}: error_rate_gate must write and read back the same production-error-rate-gate.json")
    if "STAGING_METRICS_SCRAPE_TOKEN" in str(step):
        errors.append(f"{name}: error_rate_gate must never read the staging scrape token")
    return errors


def staging_error_rate_gate_errors(workflows):
    """The error-rate promotion gate is dispatch-gated rehearsal plus live plumbing.

    The input has exactly five pinned dispatch-only readers: run identity,
    soak hold, prepare, error-rate gate and preview exclusion. The
    first two distinguish expected-red proofs and prevent interrupting an
    observation window; only the gate judges the rehearsal firing. It scrapes live staging /ops/metrics otherwise,
    failing the stage so auto-rollback runs. The scrape token is optional
    (absent means a recorded skip, pinned in the gate script's tests); the
    rehearsal path needs no secret. No production input/binding may carry it.
    """
    errors = []
    for name, workflow in workflows.items():
        if name in ("deploy-staging.yml", "deploy-production.yml"):
            continue
        dependency_mentions = 0
        if name == STAGING_SOAK and admitted_soak(workflows):
            # The metrics client imports this file. Only count its exact checkout entries.
            for job in ("begin", "finish"):
                checkout = workflow["jobs"][job]["steps"][1]["with"]
                if f"/wrangler/scripts/{ERROR_RATE_GATE_SCRIPT}" in checkout.get("sparse-checkout", "").splitlines():
                    dependency_mentions += 1
        text = str(workflow)
        for marker in ERROR_RATE_MARKERS:
            allowed_mentions = dependency_mentions if marker == ERROR_RATE_GATE_SCRIPT else 0
            if text.count(marker) > allowed_mentions:
                errors.append(f"{name}: error-rate gate marker {marker} outside deploy-staging/deploy-production")
    staging = workflows.get("deploy-staging.yml") or {}
    text = str(staging)
    if text.count("inputs.inject_error_rate_spike") != 5:
        errors.append("deploy-staging.yml: rehearsal input belongs only to identity, hold, prepare, error gate and preview exclusion")
    if staging.get("run-name") != REHEARSAL_RUN_NAME:
        errors.append("deploy-staging.yml: rehearsal identity must be pinned to the dispatch-only switch")
    hold = ((staging.get("jobs") or {}).get("soak-hold") or {}).get("steps") or []
    if len(hold) != 1 or hold[0].get("env") != SOAK_HOLD_ENV:
        errors.append("deploy-staging.yml: rehearsal must honor the soak hold")
    steps = ((staging.get("jobs") or {}).get("deploy") or {}).get("steps") or []
    armed = [step for step in steps
             if isinstance(step, dict) and "INJECT_ERROR_RATE_SPIKE" in str(step)]
    if len(armed) != 1:
        errors.append("deploy-staging.yml: exactly one deploy step may carry the error-rate drill switch")
        return errors
    step = armed[0]
    if step.get("id") != "error_rate_gate":
        errors.append("deploy-staging.yml: the error-rate drill switch must live on the error_rate_gate step")
    env = step.get("env") or {}
    if env.get("INJECT_ERROR_RATE_SPIKE") != ERROR_RATE_EXPRESSION:
        errors.append("deploy-staging.yml: error-rate rehearsal must use the pinned dispatch-only expression")
    if "METRICS_SCRAPE_TOKEN" not in env:
        errors.append("deploy-staging.yml: error_rate_gate must bind the optional scrape token by name")
    run = str(step.get("run") or "")
    for needle in ("scripts/promotion-error-gate.mjs", "--metrics-url", "--evidence",
                   "--rehearsal-firing",
                   '[ "$INJECT_ERROR_RATE_SPIKE" = "true" ]'):
        if run.count(needle) != 1:
            errors.append(f"deploy-staging.yml: error_rate_gate step must contain exactly one {needle}")
    # The evidence filename appears exactly twice: the --evidence write path
    # and the read-back print, which must name the same file.
    if run.count("error-rate-gate.json") != 2:
        errors.append("deploy-staging.yml: error_rate_gate must write and read back the same error-rate-gate.json")
    return errors


def staging_fault_injection_errors(workflows):
    """The remediation-drill switches are dispatch-only, staging-only plumbing.

    Same shape as the gateway-failure injection above: each switch is read by
    exactly one pinned dispatch-only expression in exactly one staging step,
    the step hands only the prepare flags to the generated staging deploy
    config, and every other workflow — deploy-production above all — must not
    mention any fault marker at all, so no route can forward a drill to
    production.
    """
    errors = []
    for name, workflow in workflows.items():
        if name == "deploy-staging.yml":
            continue
        text = str(workflow)
        for marker in FAULT_MARKERS:
            if marker in text:
                errors.append(f"{name}: remediation-fault marker {marker} outside deploy-staging")
    staging = workflows.get("deploy-staging.yml") or {}
    text = str(staging)
    for input_name in ("inject_voice_stall", "inject_unpaired_disconnect"):
        if text.count(f"inputs.{input_name}") != 1:
            errors.append(f"deploy-staging.yml: {input_name} must be read exactly once")
    steps = ((staging.get("jobs") or {}).get("deploy") or {}).get("steps") or []
    armed = [step for step in steps
             if isinstance(step, dict) and ("INJECT_VOICE_STALL" in str(step)
                                            or "INJECT_UNPAIRED_DISCONNECT" in str(step))]
    if len(armed) != 1:
        errors.append("deploy-staging.yml: exactly one deploy step may carry the fault switches")
        return errors
    step = armed[0]
    env = step.get("env") or {}
    for var, expression in FAULT_EXPRESSIONS.items():
        if env.get(var) != expression:
            errors.append(f"deploy-staging.yml: {var} must use the pinned dispatch-only expression")
    run = str(step.get("run") or "")
    for needle in ("--inject-voice-stall", "--inject-unpaired-disconnect",
                   '[ "$INJECT_VOICE_STALL" = "true" ]',
                   '[ "$INJECT_UNPAIRED_DISCONNECT" = "true" ]'):
        if run.count(needle) != 1:
            errors.append(f"deploy-staging.yml: fault step must contain exactly one {needle}")
    return errors


def staging_pinned_sha_errors(workflows):
    """The pinned-SHA arm/disarm is dispatch-only, exact and ancestor-checked.

    A dispatch may name its exact commit; an empty dispatch always
    deploys the workflow head. All three jobs check out the pinned
    dispatch-or-head ref at full depth, and each carries one SHA step that
    resolves the same expression through the environment, proves HEAD equals
    it, enforces a full 40-hex shape and refuses anything that is not an
    ancestor of origin/main. The five common refusals cover workflow ref,
    shape, length, checkout equality and ancestry; deploy also refuses a
    stale workflow head or an unintentional prior pin. The workflow-ref refusal comes
    first: the job must itself run from `refs/heads/main`, an in-file
    fail-closed backstop behind the Environment branch policy (a job-level
    `if:` would skip silently instead, so the job still carries none). Eight reads use the pinned expression (three checkout refs, three
    SHA-step envs, the schema gate's --source-sha env, the user-flow
    synthetic's expected SHA). The other reads bind the reviewed run title,
    reviewed plan source and history verdict. Build identity and provenance follow the
    validated SHA through the deploy job's DEPLOY_SHA export, pinned by
    staging_deploy_identity_errors. Every other workflow must not mention the
    switch at all, except deploy-production, which carries its own reviewed
    sha input (the production guard's verified SHA) pinned by its own checks.
    """
    errors = []
    for name, workflow in workflows.items():
        if name in ("deploy-staging.yml", "deploy-production.yml", "deploy-music-production.yml"):
            continue
        if name == "staging-rollback-drill.yml":
            steps = ((workflow.get("jobs") or {}).get("proof") or {}).get("steps") or []
            env = (steps[1].get("env") or {}) if len(steps) > 1 else {}
            if env.get("REQUESTED_SHA") == "${{ inputs.sha }}" and str(workflow).count("inputs.sha") == 1:
                continue  # Only the reviewed proof binding may read this input.
        if "inputs.sha" in str(workflow) and not (name == STAGING_SOAK and admitted_soak(workflows)):
            errors.append(f"{name}: pinned-sha marker inputs.sha outside the deploy workflows")
    staging = workflows.get("deploy-staging.yml") or {}
    text = str(staging)
    if text.count("inputs.sha") != 11:
        errors.append("deploy-staging.yml: sha must be read exactly eleven times "
                      "(three checkouts, three SHA steps, the schema gate env, "
                      "the user-flow synthetic expected SHA, the history guard comparison, "
                      "the reviewed run identity and the reviewed plan source)")
    if text.count(DEPLOY_SHA_EXPRESSION) != 8:
        errors.append("deploy-staging.yml: eight SHA reads must use the pinned dispatch-or-head expression")
    jobs = staging.get("jobs") or {}
    for job_id in ("schema-gate", "roles-gate", "deploy"):
        job = jobs.get(job_id) or {}
        steps = job.get("steps") or []
        checkouts = [step for step in steps
                     if str(step.get("uses", "")).startswith("actions/checkout@")]
        if job_id in ("deploy", "schema-gate"):
            # The deploy and reviewed plan proof use workflow-head tooling
            # even when the deployed pin predates these scripts.
            tooling = [step for step in checkouts
                       if (step.get("with") or {}).get("path") == "tooling"]
            if len(tooling) != 1:
                errors.append(f"deploy-staging.yml:{job_id}: must carry exactly one "
                              "workflow-head tooling checkout")
            else:
                tooling_with = tooling[0].get("with") or {}
                if tooling_with.get("ref") != "${{ github.sha }}":
                    errors.append(f"deploy-staging.yml:{job_id}: tooling checkout must pin "
                                  "the workflow head, never the deployed ref")
                if tooling_with.get("fetch-depth") != "1":
                    errors.append(f"deploy-staging.yml:{job_id}: tooling checkout must stay shallow")
            checkouts = [step for step in checkouts
                         if (step.get("with") or {}).get("path") != "tooling"]
        if len(checkouts) != 1:
            errors.append(f"deploy-staging.yml:{job_id}: must check out exactly once")
            continue
        with_ = checkouts[0].get("with") or {}
        if with_.get("ref") != DEPLOY_SHA_EXPRESSION:
            errors.append(f"deploy-staging.yml:{job_id}: checkout must pin the dispatch-or-head ref")
        if with_.get("fetch-depth") != "0":
            errors.append(f"deploy-staging.yml:{job_id}: checkout must be full-depth for the ancestry check")
        sha_steps = [step for step in steps
                     if step.get("name") == "Deploy SHA must be exact and reachable from main"]
        if len(sha_steps) != 1:
            errors.append(f"deploy-staging.yml:{job_id}: must carry exactly one pinned-SHA check step")
            continue
        step = sha_steps[0]
        if (step.get("env") or {}).get("SOURCE_SHA") != DEPLOY_SHA_EXPRESSION:
            errors.append(f"deploy-staging.yml:{job_id}: SHA step must resolve the dispatch-or-head "
                          "SHA through the environment")
        if (step.get("env") or {}).get("WORKFLOW_REF") != "${{ github.ref }}":
            errors.append(f"deploy-staging.yml:{job_id}: SHA step must resolve the workflow ref "
                          "through the environment")
        run = str(step.get("run") or "")
        for needle in ('[ "$WORKFLOW_REF" = "refs/heads/main" ]',
                       "git rev-parse HEAD", "git fetch origin main",
                       'git merge-base --is-ancestor "$SOURCE_SHA" origin/main',
                       "[!0-9a-f]", '"${#SOURCE_SHA}"', "-eq 40"):
            if needle not in run:
                errors.append(f"deploy-staging.yml:{job_id}: SHA step must contain {needle}")
        if job_id == "deploy":
            if (str(staging).count("inputs.recover_prior_sha") != 3
                    or step.get("env", {}).get("RECOVER_PRIOR_SHA") != "${{ inputs.recover_prior_sha }}"
                    or {"if", "continue-on-error"} & step.keys()):
                errors.append("deploy-staging.yml:deploy: recovery opt-in belongs only to the SHA step, prepare and preview exclusion")
            reviewed = [entry for entry in steps if entry.get("id") == "reviewed-source"]
            expected_env = {"GH_TOKEN": "${{ github.token }}", "SOURCE_SHA": "${{ env.DEPLOY_SHA }}",
                            "REVIEWED_PLAN": "${{ inputs.reviewed_plan }}", "RECOVERY_PAIR": "${{ inputs.recovery_pair }}",
                            "FRESH_PLAN": "${{ needs.schema-gate.outputs.recovery_plan }}",
                            "VOICE_SYNTHETIC_REQUIRED": "${{ vars.VOICE_SYNTHETIC_REQUIRED }}"}
            if (step.get("env", {}).get("REVIEWED_PLAN") != "${{ inputs.reviewed_plan }}"
                    or 'if [ -z "${REVIEWED_PLAN:-}" ]; then' not in run
                    or len(reviewed) != 1 or reviewed[0].get("if") != "${{ inputs.reviewed_plan != '' }}"
                    or reviewed[0].get("env") != expected_env or "continue-on-error" in reviewed[0]
                    or "python3 ../tooling/scripts/staging_qualification.py" not in reviewed[0].get("run", "")
                    or steps.index(reviewed[0]) != steps.index(step) + 2
                    or job.get("outputs", {}).get("reviewed_source") != "${{ steps.reviewed-source.outputs.source_sha }}"):
                errors.append("deploy-staging.yml:deploy: reviewed opt-in must run the protected authorizer before staging writes")
        # Flipping any refusal green, including the ancestry check, trips this count.
        if run.count("exit 1") != (9 if job_id == "deploy" else 5):
            errors.append(f"deploy-staging.yml:{job_id}: SHA step must preserve every pinned refusal")
        # The workflow-ref refusal runs before the shape check: a job not
        # running from main stops before it can judge or touch anything else.
        if ('"$WORKFLOW_REF"' in run and "[!0-9a-f]" in run
                and run.index('"$WORKFLOW_REF"') > run.index("[!0-9a-f]")):
            errors.append(f"deploy-staging.yml:{job_id}: SHA step must check the workflow ref "
                          "before the 40-hex shape")
        # The shape check runs before the checkout equality: HEAD is always a
        # full SHA, so an equality-first order would refuse a short or branch
        # pin with no message before the shape refusal could explain it.
        if ("[!0-9a-f]" in run and "git rev-parse HEAD" in run
                and run.index("[!0-9a-f]") > run.index("git rev-parse HEAD")):
            errors.append(f"deploy-staging.yml:{job_id}: SHA step must check the 40-hex shape "
                          "before the checkout equality")
    gate_run = ((jobs.get("schema-gate") or {}).get("steps") or [])
    gate_run = [step for step in gate_run if "staging_schema_gate.py" in str(step.get("run") or "")]
    if len(gate_run) != 1 or (gate_run[0].get("env") or {}).get("SOURCE_SHA") != DEPLOY_SHA_EXPRESSION:
        errors.append("deploy-staging.yml:schema-gate: gate step must check the dispatch-or-head source")
    return errors


def staging_full_window_errors(workflow, name="deploy-staging.yml"):
    """deploy-staging holds the canonical lifecycle lock for the whole workflow.

    The group lives at workflow level only (no job re-holds it, which would
    deadlock), the two reusable callers pass the grant only from declared deploy
    outputs, and a separate `staging-use-release` job stops the window after
    every consumer (always, never continue-on-error). Native expiry still bounds
    runner loss; this job is the courtesy stop.
    """
    errors = []
    if workflow.get("concurrency") != {"group": STAGING_LIFECYCLE_GROUP, "cancel-in-progress": "false", "queue": "max"}:
        errors.append(f"{name}: must hold the canonical staging-lifecycle group for the whole workflow, "
                      "never cancelling")
    jobs = workflow.get("jobs") or {}
    for job_id, job in jobs.items():
        if "concurrency" in job:
            errors.append(f"{name}:{job_id}: must not re-hold a lock inside the full-window group")
    deploy = jobs.get("deploy") or {}
    rollback = [step for step in deploy.get("steps", []) if step.get("id") == "auto_rollback"]
    if len(rollback) != 1 or (rollback[0].get("env") or {}).get("STAGING_USE_EXPIRES_AT") != \
            "${{ steps.use.outputs.expires_at }}":
        errors.append(f"{name}: rollback must retain the original finite-use expiry")
    if len(rollback) != 1 or not re.search(
            r"(?m)^\s*python3 \.\./tooling/scripts/worker_container_rollback\.py rollback \\\s*$",
            str(rollback[0].get("run") or "")):
        errors.append(f"{name}: rollback must use the workflow-head tooling checkout")
    declared = deploy.get("outputs") or {}
    expected_outputs = {"staging_use_expires_at": "expires_at", "staging_use_sha": "sha",
                        "staging_use_deployment": "deployment_id"}
    for key, output in expected_outputs.items():
        if declared.get(key) != f"${{{{ steps.use.outputs.{output} }}}}":
            errors.append(f"{name}:deploy: {key} must come from the acquired window")
    for job_id, workflow_file in (("voice-synthetic", "voice-synthetic.yml"),
                                  ("help-embed-synthetic", "help-embed-synthetic.yml")):
        job = jobs.get(job_id) or {}
        if job.get("secrets") != {
                "TWO_VOICE_SYNTHETIC_BOT_TOKEN": "${{ secrets.TWO_VOICE_SYNTHETIC_BOT_TOKEN }}",
                "STAGING_OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}:
            errors.append(f"{name}:{job_id}: must forward exactly the test and control tokens by name")
        grant = job.get("with") or {}
        if set(grant) != set(STAGING_USE_INPUTS) | {"deploy_staging_call"}:
            errors.append(f"{name}:{job_id}: must pass the deploy marker and exactly the three staging_use inputs")
            continue
        if grant["deploy_staging_call"] != "true":
            errors.append(f"{name}:{job_id}: deploy marker must be true")
        for key in STAGING_USE_INPUTS:
            if grant[key] != f"${{{{ needs.deploy.outputs.{key} }}}}":
                errors.append(f"{name}:{job_id}: {key} must come from the matching deploy output")
        if "concurrency" in job or job.get("uses") != f"./.github/workflows/{workflow_file}":
            errors.append(f"{name}:{job_id}: must call its reusable workflow without its own lock")
    release = jobs.get("staging-use-release") or {}
    wanted = {"deploy", "voice-synthetic", "help-embed-synthetic", "user-flow-synthetic",
              "pinned-history-guard", "certify-promotion"}
    needs = release.get("needs")
    if not isinstance(needs, list) or len(needs) != len(wanted) or set(needs) != wanted:
        errors.append(f"{name}:staging-use-release: must need every window job")
    expiry = "needs.deploy.outputs.staging_use_expires_at"
    if release.get("if") != f"always() && {expiry} != ''":
        errors.append(f"{name}:staging-use-release: must always clean up an issued deploy window")
    if release.get("environment") != "staging" or release.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:staging-use-release: must read only the staging Environment with contents:read")
    if {"defaults", "env"} & workflow.keys() or {"defaults", "env", "container", "services"} & release.keys():
        errors.append(f"{name}:staging-use-release: must use the checkout and default runner environment")
    if "continue-on-error" in release:
        errors.append(f"{name}:staging-use-release: a failed stop must fail the run")
    if not runner_allowed("staging-use-release", release.get("runs-on")):
        errors.append(f"{name}:staging-use-release: must use the explicit ubuntu-latest runner for job "
                      "'staging-use-release'")
    steps = [{key: value for key, value in step.items() if key != "name"}
             for step in release.get("steps") or []]
    checkout = STAGING_TOOLING_STEPS[0]
    release_checkout = {**checkout, "with": {
        **checkout["with"],
        "sparse-checkout": "/wrangler/scripts/is-direct-invocation.mjs\n"
                           "/wrangler/scripts/ownership-control-response.mjs\n"
                           "/wrangler/scripts/staging-use-pipeline.mjs\n"
                           "/wrangler/scripts/staging-use.mjs\n",
        "sparse-checkout-cone-mode": "false",
    }}
    if steps != [
        release_checkout,
        STAGING_TOOLING_STEPS[1],
        {"run": "node wrangler/scripts/staging-use-pipeline.mjs finish",
         "env": {**STAGING_CONTROL_ENV,
                 "STAGING_USE_EXPIRES_AT": f"${{{{ {expiry} }}}}",
                 "STAGING_USE_RECEIPT": STAGING_USE_RELEASE_RECEIPT}},
        staging_receipt_upload("deploy", "stop", STAGING_USE_RELEASE_RECEIPT),
    ]:
        errors.append(f"{name}:staging-use-release: must use pinned tooling, finish the exact window and retain its receipt")
    return errors


def soak_hold_errors(workflow, name="deploy-staging.yml"):
    """The hold defers error-rate rehearsal dispatches, never as a quiet green.

    While staging is held armed for a remediation-drill soak, a rehearsal
    must fail fast instead of reporting success without deploying. Other
    dispatches bypass the hold. One job runs first on every dispatch
    (no `if:`, no `needs:`, no environment, no checkout): a single step
    binds the hold deadline, event and pinned dispatch-only proof flag. It
    exits 0 for a non-proof dispatch, empty var or expired deadline (fail open),
    and exits 1 for an unparsable or over-long value
    (fail closed with a fix-it message) or an armed hold. Both the expiry and
    the deferral leave a job-summary line. The gates wait on this job; the
    deploy and the synthetic follow transitively, so a failed hold skips them
    and fails the run red.
    """
    errors = []
    jobs = workflow.get("jobs") or {}
    job = jobs.get("soak-hold") or {}
    if job.get("name") != "soak hold (defer error-rate rehearsals while armed)":
        errors.append(f"{name}:soak-hold: consumer job identity changed")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:soak-hold: must keep contents:read only")
    if not runner_allowed("soak-hold", job.get("runs-on")):
        errors.append(f"{name}:soak-hold: must use the explicit ubuntu-latest runner for job 'soak-hold'")
    if job.get("timeout-minutes") != "5":
        errors.append(f"{name}:soak-hold: timeout must stay 5 minutes")
    for key in ("if", "needs", "uses", "environment", "services", "container",
                "continue-on-error", "strategy", "env"):
        if key in job:
            errors.append(f"{name}:soak-hold: must not set {key} "
                          "(it runs first, on every trigger, with no bindings)")
    text = str(job)
    if "secrets." in text:
        errors.append(f"{name}:soak-hold: must never read secrets")
    steps = job.get("steps", [])
    if len(steps) != 1 or any("if" in step or "continue-on-error" in step for step in steps):
        errors.append(f"{name}:soak-hold: must run exactly one unconditional check step")
        return errors
    step = steps[0]
    if step.get("env") != SOAK_HOLD_ENV:
        errors.append(f"{name}:soak-hold: step must bind exactly the hold deadline, event and rehearsal "
                      "via the environment")
    run = str(step.get("run") or "")
    for needle in ("set -euo pipefail", '[ "$EVENT" = "workflow_dispatch" ] && [ "${REHEARSAL:-false}" = "false" ]', '[ -z "$HOLD_UNTIL" ]',
                   'date -u -d "$HOLD_UNTIL" +%s', "14400", "GITHUB_STEP_SUMMARY", "::error::"):
        if needle not in run:
            errors.append(f"{name}:soak-hold: missing pin {needle}")
    if run.count("exit 1") != 3 or run.count("exit 0") != 3:
        errors.append(f"{name}:soak-hold: must exit 0 for dispatch/empty/expired and "
                      "1 for unparsable/over-long/armed")
    if "uses" in step or "${{" in run:
        errors.append(f"{name}:soak-hold: step must use the environment only, never an inline expression")
    return errors


USER_FLOW_PROBE_ENV = {
    "STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}",
    "EXPECTED_SHA": DEPLOY_SHA_EXPRESSION,
    "STAGING_PREVIEW_AUTHORIZATION": (
        "${{ inputs.verify_automod_preview && !inputs.recover_prior_sha && !inputs.inject_error_rate_spike && "
        "needs.deploy.outputs.promotion_clean == 'true' && needs.deploy.outputs.staging_use_sha == github.sha && "
        "format('Bearer {0}', secrets.STAGING_OWNERSHIP_CONTROL_TOKEN) || '' }}"),
    "STAGING_USE_EXPIRES_AT": "${{ needs.deploy.outputs.staging_use_expires_at }}",
    "STAGING_USE_DEPLOYMENT": "${{ needs.deploy.outputs.staging_use_deployment }}",
}
USER_FLOW_PROBE_RUN = r'''set -euo pipefail
if [ -z "$STAGING_WORKER_URL" ]; then
  echo "::error::STAGING_WORKER_URL is unset; the user-flow synthetic has zero samples, refusing to certify"
  exit 1
fi
python3 scripts/staging_health_contract_probe.py --expected-sha "$EXPECTED_SHA" \
  --evidence "$RUNNER_TEMP/staging-user-flow-synthetic.json"'''

def staging_qualification_assert_errors(job, job_id, entry, receipt, artifact):
    label = f"deploy-staging.yml:{job_id}"
    errors = []
    if job.get("environment") != "staging" or "env" in job or "continue-on-error" in job:
        errors.append(f"{label}: must use staging with no shared env or tolerated failure")
    steps = job.get("steps") or []
    assertions = [step for step in steps if any(
        script in str(step.get("run", ""))
        for script in ("staging-use.mjs", "staging-use-pipeline.mjs"))]
    if len(assertions) != 1:
        return errors + [f"{label}: must have exactly one staging window assertion"]
    ready = assertions[0]
    expected_env = {**STAGING_CONTROL_ENV,
                    "STAGING_USE_SHA": "${{ needs.deploy.outputs.staging_use_sha }}",
                    "STAGING_USE_DEPLOYMENT": "${{ needs.deploy.outputs.staging_use_deployment }}",
                    "STAGING_USE_EXPIRES_AT": "${{ needs.deploy.outputs.staging_use_expires_at }}",
                    "STAGING_USE_RECEIPT": f"${{{{ runner.temp }}}}/{receipt}"}
    if (set(ready) - {"name"} != {"run", "env"}
            or ready.get("run") != "node wrangler/scripts/staging-use.mjs ready"
            or ready.get("env") != expected_env):
        errors.append(f"{label}: readiness must unconditionally assert the exact deploy grant")
    consumers = [step for step in steps if entry in str(step.get("run", ""))]
    if len(consumers) != 1 or steps.index(ready) >= steps.index(consumers[0]):
        errors.append(f"{label}: readiness must precede the consumer")
    uploads = [step for step in steps if (step.get("with") or {}).get("path") == expected_env["STAGING_USE_RECEIPT"]]
    if len(uploads) != 1 or {k: v for k, v in uploads[0].items() if k != "name"} != {
            "if": "always()", "uses": "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
            "with": {"name": f"{artifact}-${{{{ github.run_id }}}}-${{{{ github.run_attempt }}}}",
                     "path": expected_env["STAGING_USE_RECEIPT"], "if-no-files-found": "error", "retention-days": "14"}}:
        errors.append(f"{label}: must always retain the assertion receipt for 14 days")
    for step in steps:
        if job_id == "user-flow-synthetic" and step in consumers and step.get("env") == USER_FLOW_PROBE_ENV:
            step = {key: value for key, value in step.items() if key != "env"}
        if step is not ready and ("secrets." in str(step) or "ownership_control" in str(step).lower()):
            errors.append(f"{label}: control credential must stay in the readiness step only")
        if job_id == "certify-promotion" and step is not ready and any(marker in str(step).lower() for marker in DEPLOY_MARKERS):
            errors.append(f"{label}: only the exact readiness step may probe staging")
    if any(marker in str(job).lower() for marker in DEPLOY_MARKERS[:4]):
        errors.append(f"{label}: must never deploy")
    return errors


def user_flow_synthetic_errors(workflow, name="deploy-staging.yml"):
    """The exact-SHA user-flow synthetic gates promotion, read-only.

    One job runs after the deploy with a step-scoped readiness credential and no
    write grant: it checks out the reviewed probe from the workflow head and
    runs the read-only staging health-contract probe pinned to the deployed
    dispatch-or-head SHA, refusing when the staging origin is unset.
    certify-promotion needs it, so a red or skipped synthetic certifies no
    bytes, and the production guard refuses a staging attempt without a
    successful job of this exact name (scripts/test-deploy-production.py).
    """
    errors = []
    jobs = workflow.get("jobs") or {}
    job = jobs.get("user-flow-synthetic") or {}
    if job.get("name") != "staging user-flow synthetic (exact SHA)":
        errors.append(f"{name}:user-flow-synthetic: job identity changed (the production guard reads it by name)")
    if job.get("needs") != "deploy":
        errors.append(f"{name}:user-flow-synthetic: must run after the deploy")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:user-flow-synthetic: must keep contents:read only")
    if not runner_allowed("user-flow-synthetic", job.get("runs-on")):
        errors.append(f"{name}:user-flow-synthetic: must use the explicit ubuntu-latest runner "
                      "for job 'user-flow-synthetic'")
    if "defaults" in job or {"defaults", "env"} & workflow.keys():
        errors.append(f"{name}:user-flow-synthetic: must use the checkout and default runner environment")
    for key in ("if", "uses", "services", "container",
                "continue-on-error", "strategy", "concurrency"):
        if key in job:
            errors.append(f"{name}:user-flow-synthetic: must not set {key}")
    errors.extend(staging_qualification_assert_errors(job, "user-flow-synthetic",
                  "staging_health_contract_probe.py", "staging-use-user-flow.jsonl", "staging-use-user-flow"))
    steps = [{key: value for key, value in step.items() if key != "name"}
             for step in job.get("steps") or []]
    checkout, setup_node = STAGING_TOOLING_STEPS
    scoped_checkout = {**checkout, "with": {
        **checkout["with"],
        "sparse-checkout": "/scripts/build_identity.py\n"
                           "/scripts/script_intake.py\n"
                           "/scripts/staging_health_contract_probe.py\n"
                           "/wrangler/scripts/is-direct-invocation.mjs\n"
                           "/wrangler/scripts/ownership-control-response.mjs\n"
                           "/wrangler/scripts/staging-use.mjs\n",
        "sparse-checkout-cone-mode": "false",
    }}
    if (len(steps) != 6 or steps[:2] != [scoped_checkout, setup_node]
            or steps[2].get("run") != "node wrangler/scripts/staging-use.mjs ready"
            or (steps[3].get("with") or {}).get("path") != "${{ runner.temp }}/staging-use-user-flow.jsonl"
            or steps[5] != {"if": "always()", "uses": STAGING_UPLOAD_USES,
                            "with": {"name": "staging-user-flow-synthetic",
                                     "path": "${{ runner.temp }}/staging-user-flow-synthetic.json",
                                     "if-no-files-found": "ignore", "retention-days": "14"}}):
        errors.append(f"{name}:user-flow-synthetic: must use pinned tooling, readiness, probe and evidence steps in order")
    else:
        probe = steps[4]
        if probe.get("env") != USER_FLOW_PROBE_ENV:
            errors.append(f"{name}:user-flow-synthetic: preserve the exact origin, SHA and preview authority")
        if set(probe) != {"run", "env"} or str(probe["run"]).strip() != USER_FLOW_PROBE_RUN:
            errors.append(f"{name}:user-flow-synthetic: preview authority must run only the exact readback probe")
    if str(workflow).count("inputs.verify_automod_preview") != 1 or "DISCORD_STAGING_BOT_TOKEN" in str(workflow):
        errors.append(f"{name}:user-flow-synthetic: keep preview opt-in and its credential in the pinned probe")
    certify = jobs.get("certify-promotion") or {}
    if "user-flow-synthetic" not in (certify.get("needs") or []):
        errors.append(f"{name}:certify-promotion: must need the user-flow synthetic")
    return errors


def pinned_history_guard_errors(workflow, name="deploy-staging.yml"):
    """A pinned drill deploy stays red, so it never reads as staging history.

    The production guard keys staging runs by head SHA: a dispatch that
    deploys a pinned SHA below the workflow head would otherwise mint a
    successful run for a commit that never served staging. One job runs after
    the voice synthetic (a deploy-job step cannot judge: a failure there
    would auto-roll back the drill build): a single step binds the raw pin
    and the head, passes when the pin is empty or equal to the head (the
    deploy served the head, so the run is honest history), and fails the run
    red otherwise with the reason. The drill still deploys and the synthetic
    still runs; only the run verdict is red, exactly like the rollback
    drill's intentionally-red run.
    """
    errors = []
    jobs = workflow.get("jobs") or {}
    job = jobs.get("pinned-history-guard") or {}
    if job.get("name") != "pinned drill deploys stay red (not staging history)":
        errors.append(f"{name}:pinned-history-guard: consumer job identity changed")
    if job.get("needs") != ["deploy", "voice-synthetic"]:
        errors.append(f"{name}:pinned-history-guard: must run after the voice synthetic "
                      "(it judges a deployed drill)")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:pinned-history-guard: must keep contents:read only")
    if not runner_allowed("pinned-history-guard", job.get("runs-on")):
        errors.append(f"{name}:pinned-history-guard: must use the explicit ubuntu-latest runner "
                      "for job 'pinned-history-guard'")
    if job.get("timeout-minutes") != "5":
        errors.append(f"{name}:pinned-history-guard: timeout must stay 5 minutes")
    for key in ("if", "uses", "environment", "services", "container",
                "continue-on-error", "strategy", "env"):
        if key in job:
            errors.append(f"{name}:pinned-history-guard: must not set {key} "
                          "(it judges after the synthetic, with no bindings)")
    if "secrets." in str(job):
        errors.append(f"{name}:pinned-history-guard: must never read a secret")
    steps = job.get("steps", [])
    if len(steps) != 1 or any("if" in step or "continue-on-error" in step for step in steps):
        errors.append(f"{name}:pinned-history-guard: must run exactly one unconditional verdict step")
        return errors
    step = steps[0]
    if step.get("env") != {"PINNED_SHA": "${{ inputs.sha }}", "HEAD_SHA": "${{ github.sha }}",
                           "REVIEWED_SOURCE": "${{ needs.deploy.outputs.reviewed_source }}"}:
        errors.append(f"{name}:pinned-history-guard: step must bind exactly the pin and the head "
                      "via the environment")
    run = str(step.get("run") or "")
    for needle in ("set -euo pipefail", '[ -z "$PINNED_SHA" ]', '[ "$PINNED_SHA" = "$HEAD_SHA" ]',
                   '[ "$PINNED_SHA" = "${REVIEWED_SOURCE:-}" ]', "not staging history", "::error::"):
        if needle not in run:
            errors.append(f"{name}:pinned-history-guard: missing pin {needle}")
    if run.count("exit 1") != 1 or run.count("exit 0") != 1:
        errors.append(f"{name}:pinned-history-guard: must exit 0 for head deploys and 1 for pins below the head")
    if "uses" in step or "${{" in run:
        errors.append(f"{name}:pinned-history-guard: step must use the environment only, "
                      "never an inline expression")
    return errors


def staging_deploy_identity_errors(workflow, name="deploy-staging.yml"):
    """A pinned drill deploy stamps the pin, never the workflow head.

    The checkout builds the pinned commit, so every build-identity and
    provenance consumer in the deploy job must stamp the validated
    dispatch-or-head SHA: the deploy SHA step exports it as DEPLOY_SHA, the
    prepare step supplies it as STAGING_SOURCE_SHA for BOT_BUILD_REVISION,
    CONTAINER_RELEASE and the baseline receipt the verify step judges
    against, and the wrangler --message, the ownership and rollback actors
    and the promotion-gate SHA resolve it. Stamping the head instead would
    serve the pin labeled as the head, break the runbook's read-the-serving-
    SHA-from-build_revision step and poison the next rollback snapshot's
    serving_sha (recorded from the workers/message annotation). No other
    github.sha may appear in the deploy job outside the two pinned
    dispatch-or-head expressions (checkout ref, SHA-step env) and the
    workflow-head tooling checkout ref (which runs deploy_id.py for pins
    whose commits predate it).
    """
    errors = []
    jobs = workflow.get("jobs") or {}
    deploy = jobs.get("deploy") or {}
    steps = deploy.get("steps") or []

    def find(label, predicate):
        found = [step for step in steps if predicate(step)]
        if len(found) != 1:
            errors.append(f"{name}:deploy: must carry exactly one {label}")
            return None
        return found[0]

    sha_step = find("SHA check step",
                    lambda step: step.get("name") == "Deploy SHA must be exact and reachable from main")
    if sha_step is not None and 'echo "DEPLOY_SHA=$SOURCE_SHA" >> "$GITHUB_ENV"' not in str(sha_step.get("run") or ""):
        errors.append(f"{name}:deploy: SHA step must export the validated dispatch-or-head SHA")
    prepare = find("staging identity snapshot step",
                   lambda step: step.get("name") == "Snapshot staging identity and generate per-deploy image provenance")
    if prepare is not None:
        env = prepare.get("env") or {}
        if env.get("STAGING_SOURCE_SHA") != "${{ env.DEPLOY_SHA }}" or "GITHUB_SHA" in env:
            errors.append(f"{name}:deploy: prepare must bind STAGING_SOURCE_SHA and preserve the workflow GITHUB_SHA")
        if (env.get("ROLLBACK_REHEARSAL_PREPARE") != ROLLBACK_REHEARSAL_PREPARE
                or {"if", "continue-on-error"} & prepare.keys()
                or 'python3 "$prepare_root"/scripts/staging_rollout.py prepare' not in prepare.get("run", "")
                or "--config wrangler.toml" not in prepare.get("run", "")):
            errors.append(f"{name}:deploy: prepare must route rollback rehearsals with the candidate config")
    wrangler = find("wrangler deploy step", lambda step: step.get("id") == "deploy")
    if wrangler is not None:
        command = str((wrangler.get("with") or {}).get("command") or "")
        if "--message ${{ env.DEPLOY_SHA }}" not in command or "github.sha" in command:
            errors.append(f"{name}:deploy: wrangler deploy must message the validated deploy SHA")
    takeover = find("ownership takeover step", lambda step: step.get("id") == "takeover")
    if takeover is not None and (takeover.get("env") or {}).get("OWNERSHIP_ACTOR") != \
            "github-actions:${{ github.run_id }}:${{ env.DEPLOY_SHA }}":
        errors.append(f"{name}:deploy: ownership actor must name the validated deploy SHA")
    gate = find("promotion error-rate gate step", lambda step: step.get("id") == "error_rate_gate")
    if gate is not None and (gate.get("env") or {}).get("SHA") != "${{ env.DEPLOY_SHA }}":
        errors.append(f"{name}:deploy: promotion gate must judge the validated deploy SHA")
    rollback = find("auto-rollback step", lambda step: step.get("id") == "auto_rollback")
    if rollback is not None and (rollback.get("env") or {}).get("ROLLBACK_ACTOR") != \
            "github-actions:${{ github.run_id }}:${{ env.DEPLOY_SHA }}":
        errors.append(f"{name}:deploy: rollback actor must name the validated deploy SHA")
    text = str(deploy)
    if text.count("github.sha") != text.count(DEPLOY_SHA_EXPRESSION) + 1 or text.count("github.sha") != 3:
        errors.append(f"{name}:deploy: github.sha may only appear in the checkout ref, "
                      "the SHA-step dispatch-or-head expressions and the tooling checkout ref")
    return errors


def staging_deploy_id_errors(workflow, name="deploy-staging.yml"):
    """The staging deploy ID is derived in-lane and recorded as a Deployment.

    The compute step derives `YYYY.MM.DD.N+sha7` from the validated deploy
    SHA inside the serialized staging lane (N counts today's recorded staging
    deploy IDs, so a queued entry cannot mint a duplicate) and exports it
    before the prepare step stamps it. Both ID steps run reviewed tooling
    from the workflow's own commit, since a pinned drill deploys a commit
    whose checkout may predate the script. The record step stores the deploy
    as a GitHub Deployment carrying the ID — never a tag or Release — with
    success only when the rollout verify and the error-rate gate both
    passed; it runs after the auto-rollback so bookkeeping can never gate
    recovery. No other step may call deploy_id.py.
    """
    errors = []
    jobs = workflow.get("jobs") or {}
    deploy = jobs.get("deploy") or {}
    steps = deploy.get("steps") or []

    def find(label, predicate):
        found = [step for step in steps if predicate(step)]
        if len(found) != 1:
            errors.append(f"{name}:deploy: must carry exactly one {label}")
            return None, -1
        return found[0], steps.index(found[0])

    compute, compute_at = find(
        "deploy-ID compute step",
        lambda step: step.get("name") == "Compute the deploy ID for this staging deploy")
    if compute is not None:
        if (compute.get("env") or {}).get("GH_TOKEN") != "${{ github.token }}":
            errors.append(f"{name}:deploy: compute step must list Deployments with github.token")
        run = str(compute.get("run") or "")
        if ("tooling/scripts/deploy_id.py next --environment staging --sha \"$DEPLOY_SHA\""
                not in run or '>> "$GITHUB_ENV"' not in run):
            errors.append(f"{name}:deploy: compute step must derive the staging ID "
                          "from the validated deploy SHA via reviewed tooling")
    prepare, prepare_at = find(
        "staging identity snapshot step",
        lambda step: step.get("name") == "Snapshot staging identity and generate per-deploy image provenance")
    if compute_at >= 0 and prepare_at >= 0 and compute_at > prepare_at:
        errors.append(f"{name}:deploy: compute step must run before the prepare step stamps the ID")
    verify, _ = find(
        "rollout verify step",
        lambda step: step.get("name") == "Verify exact new rollout and serving Worker/container readiness")
    if verify is not None and verify.get("id") != "verify":
        errors.append(f"{name}:deploy: verify step must carry id verify for the record step")
    gate, gate_at = find("promotion error-rate gate step",
                         lambda step: step.get("id") == "error_rate_gate")
    record, record_at = find(
        "deployment record step",
        lambda step: step.get("name") == "Record the staging deployment")
    if record is not None:
        if record.get("if") != "always() && steps.deploy.outcome == 'success'":
            errors.append(f"{name}:deploy: record step must run whenever a deploy went out")
        env = record.get("env") or {}
        if env.get("GH_TOKEN") != "${{ github.token }}":
            errors.append(f"{name}:deploy: record step must create the Deployment with github.token")
        if env.get("VERIFY_OUTCOME") != "${{ steps.verify.outcome }}":
            errors.append(f"{name}:deploy: record step must judge the rollout verify outcome")
        if env.get("GATE_OUTCOME") != "${{ steps.error_rate_gate.outcome }}":
            errors.append(f"{name}:deploy: record step must judge the error-rate gate outcome")
        run = str(record.get("run") or "")
        if ("tooling/scripts/deploy_id.py record --environment staging --sha \"$DEPLOY_SHA\""
                not in run or '--deploy-id "$DEPLOY_ID"' not in run):
            errors.append(f"{name}:deploy: record step must record the staging ID "
                          "for the validated deploy SHA via reviewed tooling")
        if "--rollback" in run:
            errors.append(f"{name}:deploy: staging has no rollback mode to record")
    if gate_at >= 0 and record_at >= 0 and record_at < gate_at:
        errors.append(f"{name}:deploy: record step must run after the error-rate gate judges")
    rollback_at = next((index for index, step in enumerate(steps)
                        if step.get("id") == "auto_rollback"), -1)
    if rollback_at >= 0 and record_at >= 0 and record_at < rollback_at:
        errors.append(f"{name}:deploy: record step must run after the auto-rollback "
                      "so bookkeeping can never gate recovery")
    if str(deploy).count("deploy_id.py") != 2:
        errors.append(f"{name}:deploy: only the compute and record steps may call deploy_id.py")
    return errors


def staging_claim_errors(claim, name="staging-migrate.yml",
                           job_name="staging-migrate (claim)",
                           manifest="staging-migrate-manifest",
                           claim_artifact="staging-migrate-apply-claim",
                           script="scripts/ci/staging_migrate_claim.py",
                           host_env="STAGING_HOST", host_input="staging_host",
                           db_env="STAGING_DATABASE", db_input="staging_database",
                           branch_env="STAGING_BRANCH_ID", branch_input="staging_branch_id"):
    """Claim transport must complete before the protected apply job waits.

    Parametrized by workflow name, job identity, artifact names, publisher
    script and host/database/branch env/input names so the production mirror
    pins the same shape with its own names.
    """
    errors = []
    prefix = f"{name}:claim:"
    staging = name == "staging-migrate.yml"
    if claim.get("name") != job_name:
        errors.append(f"{prefix} consumer job identity changed")
    if "environment" in claim or "secrets." in str(claim) or "uses" in claim:
        errors.append(f"{prefix} must be unprotected with no secrets or reusable job")
    permissions = {"contents": "read", "actions": "read"}
    if not staging:
        permissions["checks"] = "read"
    if claim.get("permissions") != permissions:
        errors.append(f"{prefix} must keep only the trusted checkout and plan read grants")
    if claim.get("needs") != "plan" or claim.get("if") != "github.ref == 'refs/heads/main' && inputs.mode == 'apply'":
        errors.append(f"{prefix} must wait for a green plan, main and mode=apply")
    if not runner_allowed("claim", claim.get("runs-on")):
        errors.append(f"{prefix} must use the claim public-hosted runner")
    steps = claim.get("steps", [])
    if len(steps) != 4 or any("if" in s or "continue-on-error" in s for s in steps):
        errors.append(f"{prefix} must execute four fail-closed transport steps")
        return errors
    checkout, fetch, publish, upload = steps
    checkout_options = {"persist-credentials": "false", "ref": "${{ github.sha }}"}
    if staging:
        checkout_options.update({
            "sparse-checkout": (
                "/scripts/build_identity.py\n"
                "/scripts/ci/staging_migrate_claim.py\n"
                "/scripts/rollback_proof.py\n"
                "/scripts/script_intake.py\n"
                "/scripts/staging_migrate_approval.py\n"
                "/scripts/staging_recovery_status.py\n"
                "/scripts/staging_rollout.py\n"
                "/scripts/worker_container_rollback.py\n"
            ),
            "sparse-checkout-cone-mode": "false",
        })
    else:
        checkout_options.update({
            "sparse-checkout": (
                "/scripts/build_identity.py\n"
                "/scripts/ci/production_migrate_claim.py\n"
                "/scripts/ci/staging_migrate_claim.py\n"
                "/scripts/production_migrate_approval.py\n"
                "/scripts/rollback_proof.py\n"
                "/scripts/script_intake.py\n"
                "/scripts/staging_migrate_approval.py\n"
                "/scripts/staging_recovery_status.py\n"
                "/scripts/staging_rollout.py\n"
                "/scripts/worker_container_rollback.py\n"
            ),
            "sparse-checkout-cone-mode": "false",
        })
    if (not str(checkout.get("uses", "")).startswith("actions/checkout@")
            or checkout.get("with") != checkout_options):
        errors.append(f"{prefix} checkout must pin the workflow head and reviewed inputs without persisted credentials")
    if (not str(fetch.get("uses", "")).startswith("actions/download-artifact@")
            or fetch.get("with") != {"name": manifest, "path": "current-plan"}):
        errors.append(f"{prefix} must read this dispatch's plan artifact, not an arbitrary run")
    pairs = [("MODE", "mode"), ("SOURCE_SHA", "source_sha"), (host_env, host_input),
             (db_env, db_input)]
    if branch_env is not None and branch_input is not None:
        pairs.append((branch_env, branch_input))
    pairs.extend([("RECOVERY_REF", "recovery_evidence_ref"),
                  ("ACL_REF", "acl_plan_ref"), ("EXPECTED_PENDING", "expected_pending"),
                  ("EXPECTED_STORE_PENDING", "expected_store_pending"),
                  ("PLAN_MANIFEST_SHA256", "plan_manifest_sha256"),
                  ("STORE_PLAN_MANIFEST_SHA256", "store_plan_manifest_sha256"),
                  ("PLAN_RUN_ID", "plan_run_id")])
    expected_env = {key: "${{ inputs." + value + " }}" for key, value in pairs}
    expected_env["GH_TOKEN"] = "${{ github.token }}"
    if staging:
        if (publish.get("id") != "request" or claim.get("outputs") != {
                "approval_digest": "${{ steps.request.outputs.digest }}",
                "approval_plan_sha256": "${{ steps.request.outputs.plan_sha256 }}",
        } or "python3 scripts/staging_migrate_approval.py prepare" not in str(publish.get("run", ""))):
            errors.append(f"{prefix} must authenticate the producing plan and export the approval binding")
    else:
        approval = ("python3 scripts/production_migrate_approval.py authorize "
                    f"current-plan/{manifest}.json {claim_artifact}.json")
        outputs = {key: "${{ steps.request.outputs." + key + " }}"
                   for key in ("external_id", "check_id", "plan_sha256", "atomic_release", "atomic_expansion")}
        if (str(publish.get("run", "")).strip().splitlines()[-1:] != [approval]
                or publish.get("id") != "request" or claim.get("outputs") != outputs):
            errors.append(f"{prefix} must verify independent approval of the exact producing plan")
    if publish.get("env") != expected_env or publish.get("shell") != "bash":
        errors.append(f"{prefix} must pass exactly the dispatch fields via env, in bash")
    script_text = str(publish.get("run", ""))
    for pin in ("set -o pipefail", f"python3 {script}",
                f"--manifest current-plan/{manifest}.json",
                f"--output {claim_artifact}.json"):
        if pin not in script_text:
            errors.append(f"{prefix} missing publisher pin {pin}")
    if not str(upload.get("uses", "")).startswith("actions/upload-artifact@"):
        errors.append(f"{prefix} must upload the claim")
    options = upload.get("with", {})
    if options != {"name": claim_artifact, "path": f"{claim_artifact}.json",
                   "if-no-files-found": "error", "retention-days": "14", "compression-level": "0"}:
        errors.append(f"{prefix} must publish the named claim with stored ZIP entries and fail if absent")
    return errors


def production_claim_errors(claim):
    """Production mirror of the claim transport (production-migrate.yml)."""
    return staging_claim_errors(
        claim,
        name="production-migrate.yml",
        job_name="production-migrate (claim)",
        manifest="production-migrate-manifest",
        claim_artifact="production-migrate-apply-claim",
        script="scripts/ci/production_migrate_claim.py",
        host_env="PRODUCTION_HOST",
        host_input="production_host",
        db_env="PRODUCTION_DATABASE",
        db_input="production_database",
        branch_env="PRODUCTION_BRANCH_ID",
        branch_input="production_branch_id",
    )


def job_env_text(job):
    """Job-level `env` plus every step's `env`: everywhere a binding can be exported."""
    return " ".join([str(job.get("env", ""))]
                    + [str(step.get("env", "")) for step in job.get("steps", [])])


def migrate_errors(workflow, *, name, plan_env, apply_env, plan_secret,
                     migrator_secret, host_input, db_input, manifest,
                     target_flag, host_flag, db_flag, other_host_flag,
                     other_db_flag, other_plan_secret, other_migrator_secret,
                     branch_input="staging_branch_id", branch_flag="--staging-branch-id",
                     branch_label="staging", other_branch_flag=None):
    """Parametrized migration-runner shape (staging and production mirrors).

    Dispatch-only with exactly the reviewed inputs (each target carries its
    own PlanetScale branch pin), three jobs
    (plan always runs through the no-reviewer plan environment, unprotected
    claim transports the apply request, apply runs only for mode=apply after a
    green plan and claim through the reviewed apply environment), each job with
    its own public-hosted runner and pipefail Run step. No push/pull_request/schedule
    trigger, no wrangler/probe markers. The caller supplies the workflow file
    name, environment names, secret names, host/database/branch input names,
    artifact prefix, runner target/host/database/branch flags and the other
    target's flags and secrets (which must never appear). A None branch pin
    skips the branch assertions for that target.
    """
    errors = []
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must be dispatch-only (no push/pull_request/schedule)")
    inputs = ((on.get("workflow_dispatch") or {}).get("inputs") or {})
    optional = {"mode", "expected_pending", "expected_store_pending",
                "plan_manifest_sha256", "store_plan_manifest_sha256", "plan_run_id"}
    expected = {"mode", "source_sha", host_input, db_input,
                "recovery_evidence_ref", "acl_plan_ref", "expected_pending",
                "expected_store_pending", "plan_manifest_sha256",
                "store_plan_manifest_sha256", "plan_run_id"}
    if branch_input is not None:
        expected.add(branch_input)
        optional.add(branch_input)
    if set(inputs) != expected:
        errors.append(f"{name}: workflow_dispatch inputs must be exactly {sorted(expected)}")
    else:
        mode = inputs.get("mode") or {}
        if (mode.get("type") != "choice"
                or set(mode.get("options") or []) != {"plan", "apply"}
                or mode.get("default") != "plan"):
            errors.append(f"{name}: mode must be plan/apply defaulting to plan")
        for key in expected - optional:
            field = inputs.get(key) or {}
            if str(field.get("required")).lower() != "true":
                errors.append(f"{name}: input {key} must be required")
        if branch_input is not None:
            branch = inputs.get(branch_input) or {}
            if (str(branch.get("required")).lower() != "false"
                    or branch.get("default") != ""
                    or "branch" not in str(branch.get("description")).lower()):
                errors.append(f"{name}: {branch_input} must stay optional, default empty, "
                              "and documented as the PlanetScale branch pin")
        pending = inputs.get("expected_pending") or {}
        if (str(pending.get("required")).lower() != "false"
                or pending.get("default") != ""
                or "ascending" not in str(pending.get("description")).lower()):
            errors.append(f"{name}: expected_pending must stay optional, default empty, "
                          "and documented as the ascending reviewed plan list")
        store_pending = inputs.get("expected_store_pending") or {}
        if (str(store_pending.get("required")).lower() != "false"
                or store_pending.get("default") != ""
                or "ascending" not in str(store_pending.get("description")).lower()):
            errors.append(f"{name}: expected_store_pending must stay optional, default empty, "
                          "and documented as the ascending reviewed store plan list")
        for key in ("plan_manifest_sha256", "store_plan_manifest_sha256", "plan_run_id"):
            field = inputs.get(key) or {}
            if str(field.get("required")).lower() != "false" or field.get("default") != "":
                errors.append(f"{name}: {key} must stay optional and default empty "
                              "(the runner requires it for apply, not the dispatch)")
        digest = inputs.get("plan_manifest_sha256") or {}
        if "sha" not in str(digest.get("description")).lower():
            errors.append(f"{name}: plan_manifest_sha256 must document the manifest-hash contract "
                          "(apply refuses unless it matches on the same source_sha)")
        store_digest = inputs.get("store_plan_manifest_sha256") or {}
        if "sha" not in str(store_digest.get("description")).lower():
            errors.append(f"{name}: store_plan_manifest_sha256 must document the store "
                          "manifest-hash contract (apply refuses unless it matches)")
        acl = inputs.get("acl_plan_ref") or {}
        if "bare" not in str(acl.get("description")).lower():
            errors.append(f"{name}: acl_plan_ref must document the bare reference contract "
                          "(refused before any DDL otherwise)")
        host_desc = inputs.get(host_input) or {}
        if "binding must match" not in str(host_desc.get("description")).lower():
            errors.append(f"{name}: {host_input} must document the binding-match contract")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"plan", "claim", "apply"}:
        errors.append(f"{name}: jobs must be exactly plan, claim and apply")
        return errors
    plan, claim, apply = jobs.get("plan", {}), jobs.get("claim", {}), jobs.get("apply", {})
    if name == "staging-migrate.yml":
        if workflow.get("concurrency") != {"group": "staging-migrate", "cancel-in-progress": "false", "queue": "max"}:
            errors.append(f"{name}: must preserve all pending staging migration requests")
        errors.extend(staging_claim_errors(claim))
    else:
        if (workflow.get("concurrency") != {"group": "production-migrate", "cancel-in-progress": "false", "queue": "max"}
                or any("concurrency" in job for job in (plan, claim))
                or apply.get("concurrency") != {"group": "deploy-production", "cancel-in-progress": "false", "queue": "max"}):
            errors.append(f"{name}: only the apply job may share the production deploy and recovery lane")
        errors.extend(production_claim_errors(claim))
    if plan.get("environment") != plan_env:
        errors.append(f"{name}:plan: must read the {plan_env} Environment binding")
    if apply.get("environment") != apply_env:
        errors.append(f"{name}:apply: must read the {apply_env} Environment binding")
    if plan.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:plan: must keep contents:read only (it produces the manifest)")
    apply_permissions = {"contents": "read", "actions": "read"}
    if name == "production-migrate.yml":
        apply_permissions["checks"] = "read"
    if apply.get("permissions") != apply_permissions:
        errors.append(f"{name}:apply: must keep the exact read-only permissions")
    if plan.get("if") != "github.ref == 'refs/heads/main'":
        errors.append(f"{name}:plan: must run only from main")
    apply_condition = "github.ref == 'refs/heads/main' && inputs.mode == 'apply'"
    if apply.get("if") != apply_condition:
        errors.append(f"{name}:apply: must run from main in apply mode")
    if apply.get("needs") != ["plan", "claim"]:
        errors.append(f"{name}:apply: must wait for a green plan and pre-approval claim")
    if name == "staging-migrate.yml":
        steps = apply.get("steps", [])
        ddl = [i for i, step in enumerate(steps) if "--apply " in str(step.get("run", ""))]
        verifier = {"name": "Verify the native staging approval", "env": {
            "GH_TOKEN": "${{ github.token }}",
            "APPROVAL_DIGEST": "${{ needs.claim.outputs.approval_digest }}",
            "APPROVAL_PLAN_SHA256": "${{ needs.claim.outputs.approval_plan_sha256 }}",
        }, "run": "python3 approval-tools/scripts/staging_migrate_approval.py verify "
                  "producing-plan/staging-migrate-manifest.json"}
        build = {"name": "Build runner", "run": "cargo build -p two-bot-cutover --bin staging-migrate --locked"}
        if (len(ddl) != 1 or ddl[0] < 2 or steps[ddl[0] - 2:ddl[0]] != [verifier, build]
                or "continue-on-error" in apply or apply.get("timeout-minutes") != "30"
                or "if" in steps[ddl[0]] or "continue-on-error" in steps[ddl[0]]):
            errors.append(f"{name}:apply: must verify the exact native approval before building and running DDL")
        checkouts = [step for step in steps if (step.get("with") or {}).get("path") == "approval-tools"]
        checkout_options = {
            "path": "approval-tools",
            "persist-credentials": "false",
            "ref": "${{ github.sha }}",
            "sparse-checkout": (
                "/scripts/build_identity.py\n"
                "/scripts/ci/staging_migrate_claim.py\n"
                "/scripts/rollback_proof.py\n"
                "/scripts/script_intake.py\n"
                "/scripts/staging_migrate_approval.py\n"
                "/scripts/staging_recovery_status.py\n"
                "/scripts/staging_rollout.py\n"
                "/scripts/worker_container_rollback.py\n"
            ),
            "sparse-checkout-cone-mode": "false",
        }
        if (len(checkouts) != 1 or not str(checkouts[0].get("uses", "")).startswith("actions/checkout@")
                or checkouts[0].get("with") != checkout_options
                or "if" in checkouts[0] or "continue-on-error" in checkouts[0]):
            errors.append(f"{name}:apply: must load the verifier at the trusted workflow SHA")
    else:
        steps = apply.get("steps", [])
        refusal = {"name": "Refuse reruns of production migration apply", "run": 'test "$GITHUB_RUN_ATTEMPT" = 1'}
        if steps[:1] != [refusal]:
            errors.append(f"{name}:apply: must fail on reruns before checkout")
        ddl = [i for i, step in enumerate(steps) if "--apply " in str(step.get("run", ""))]
        recheck = {
            "name": "Recheck the exact production approval",
            "env": {
                "GH_TOKEN": "${{ github.token }}",
                "APPROVAL_EXTERNAL_ID": "${{ needs.claim.outputs.external_id }}",
                "APPROVAL_CHECK_ID": "${{ needs.claim.outputs.check_id }}",
                "APPROVAL_PLAN_SHA256": "${{ needs.claim.outputs.plan_sha256 }}",
            },
            "run": "python3 approval-tools/scripts/production_migrate_approval.py recheck "
                   "producing-plan/production-migrate-manifest.json",
        }
        if (len(ddl) != 1 or ddl[0] < 3 or steps[ddl[0] - 1] != recheck
                or "continue-on-error" in apply or "if" in steps[ddl[0]]
                or "continue-on-error" in steps[ddl[0]]):
            errors.append(f"{name}:apply: must recheck approval immediately before DDL")
        elif ((steps[ddl[0]].get("env") or {}).get("ATOMIC_RELEASE") != "${{ needs.claim.outputs.atomic_release }}"
              or 'true) runner=./approval-tools/target/debug/staging-migrate ;;' not in steps[ddl[0]]["run"]
              or '*) exit 2 ;;' not in steps[ddl[0]]["run"]):
            errors.append(f"{name}:apply: must use the trusted runner for the approved release bundle")
        source_build = [step for step in steps if step.get("name") == "Build runner"]
        release_build = [step for step in steps if step.get("name") == "Build the protected release transaction runner"]
        if (len(source_build) != 1 or source_build[0].get("if") != "needs.claim.outputs.atomic_release == 'false'"
                or len(release_build) != 1 or release_build[0].get("if") != "needs.claim.outputs.atomic_release == 'true'"
                or release_build[0].get("working-directory") != "approval-tools"
                or release_build[0].get("env") != {"ATOMIC_EXPANSION": "${{ needs.claim.outputs.atomic_expansion }}"}
                or release_build[0].get("run", "").splitlines() != [
                    "set -eu",
                    'case "$ATOMIC_EXPANSION" in',
                    "  true) matrix=release_schema_0502_matrix.sql ;;",
                    "  false) matrix=database_role_matrix.sql ;;",
                    "  *) exit 2 ;;",
                    "esac",
                    'cmp "sql/$matrix" ../sql/database_role_matrix.sql',
                    "for path in verify_database_roles.sql web_v1.sql; do",
                    '  cmp "sql/$path" "../sql/$path"',
                    "done",
                    source_build[0].get("run"),
                ]):
            errors.append(f"{name}:apply: must build the selected runner with matched role and contract files")
        checkouts = [step for step in steps if (step.get("with") or {}).get("path") == "approval-tools"]
        if (len(checkouts) != 1 or not str(checkouts[0].get("uses", "")).startswith("actions/checkout@")
                or checkouts[0].get("with") != {"path": "approval-tools", "persist-credentials": "false",
                                               "ref": "${{ github.sha }}"}
                or "if" in checkouts[0] or "continue-on-error" in checkouts[0]):
            errors.append(f"{name}:apply: must load the verifier at the trusted workflow SHA")
    for job_id, job in (("plan", plan), ("apply", apply)):
        if not runner_allowed(job_id, job.get("runs-on")):
            errors.append(f"{name}:{job_id}: must use the explicit ubuntu-latest runner for job '{job_id}'")
        text = str(job).lower()
        if job.get("uses") is not None or any(marker in text for marker in DEPLOY_MARKERS):
            errors.append(f"{name}:{job_id}: deployment/probe alternative outside approved deploy workflows")
        run_steps = [step for step in job.get("steps", []) if "tee" in str(step.get("run", ""))]
        if not run_steps:
            errors.append(f"{name}:{job_id}: no Run step piping through tee")
        for step in run_steps:
            if step.get("shell") != "bash" or "set -o pipefail" not in str(step.get("run", "")):
                errors.append(f"{name}:{job_id}: Run step must use a pipefail shell so a "
                              "migrator refusal/failure fails the job instead of reporting green")
    plan_env_text = job_env_text(plan)
    apply_env_text = job_env_text(apply)
    plan_job, apply_job = str(plan).lower(), str(apply).lower()
    if plan_secret not in plan_env_text:
        errors.append(f"{name}:plan: must read only the {plan_secret} binding")
    if migrator_secret.lower() in plan_job:
        errors.append(f"{name}:plan: must never read the migrator {migrator_secret} binding")
    if migrator_secret not in apply_env_text:
        errors.append(f"{name}:apply: must read only the {migrator_secret} binding")
    if plan_secret.lower() in apply_job:
        errors.append(f"{name}:apply: must never read the plan {plan_secret} binding")
    # Cross-target isolation: a staging job never reads a production binding
    # and a production job never reads a staging binding, in any case or key.
    for other in (other_plan_secret.lower(), other_migrator_secret.lower()):
        if other in plan_job:
            errors.append(f"{name}:plan: must never read the other target's {other} binding")
        if other in apply_job:
            errors.append(f"{name}:apply: must never read the other target's {other} binding")
    for job_id, text in (("plan", plan_job), ("apply", apply_job)):
        if "tojson(secrets" in text.replace(" ", "") or "secrets[" in text.replace(" ", ""):
            errors.append(f"{name}:{job_id}: must name each secret explicitly "
                          "(no toJSON(secrets) or indexed secrets access)")
    plan_runs = " ".join(str(step.get("run", "")) for step in plan.get("steps", []))
    apply_runs = " ".join(str(step.get("run", "")) for step in apply.get("steps", []))
    if target_flag not in plan_runs or target_flag not in apply_runs:
        errors.append(f"{name}: must run the migrator with {target_flag} on both jobs")
    if other_host_flag in plan_runs or other_host_flag in apply_runs:
        errors.append(f"{name}: must never pass the other target's {other_host_flag} flag")
    if other_db_flag in plan_runs or other_db_flag in apply_runs:
        errors.append(f"{name}: must never pass the other target's {other_db_flag} flag")
    if other_branch_flag is not None and (other_branch_flag in plan_runs
                                          or other_branch_flag in apply_runs):
        errors.append(f"{name}: must never pass the other target's {other_branch_flag} flag")
    if host_flag not in plan_runs or host_flag not in apply_runs:
        errors.append(f"{name}: must pass {host_flag} to the runner on both jobs")
    if db_flag not in plan_runs or db_flag not in apply_runs:
        errors.append(f"{name}: must pass {db_flag} to the runner on both jobs")
    if "--plan " not in plan_runs or "--apply" in plan_runs:
        errors.append(f"{name}:plan: must run the migrator with --plan only")
    if "--apply " not in apply_runs or "--plan " in apply_runs:
        errors.append(f"{name}:apply: must run the migrator with --apply only")
    if "--plan-manifest-sha256" not in apply_runs or "--plan-run-id" not in apply_runs:
        errors.append(f"{name}:apply: must pass the plan-bound manifest hash and run id to the runner")
    if "--store-plan-manifest-sha256" not in apply_runs or "--expected-store-pending" not in apply_runs:
        errors.append(f"{name}:apply: must pass the store plan-bound manifest hash and pending list to the runner")
    if "--plan-manifest-sha256" in plan_runs or "--plan-run-id" in plan_runs:
        errors.append(f"{name}:plan: must not take plan-bound inputs (it produces the manifest)")
    if "--store-plan-manifest-sha256" in plan_runs:
        errors.append(f"{name}:plan: must not take the store plan-bound hash (it produces the manifest)")
    if "--plan-manifest-path" not in apply_runs:
        errors.append(f"{name}:apply: must pass the producing run's downloaded manifest to the runner")
    if "--plan-manifest-path" in plan_runs:
        errors.append(f"{name}:plan: must not take the provenance manifest path (it produces the manifest)")
    # PlanetScale branch pin: a target that declares the pin passes the
    # non-secret branch id to the runner on both jobs; the runner requires it
    # for `*.psdb.cloud` hosts and refuses pooled ports, `|bouncer` usernames
    # and branch mismatches before any DDL.
    if branch_flag is not None:
        if branch_flag not in plan_runs:
            errors.append(f"{name}:plan: must pass the {branch_label} branch pin to the runner")
        if branch_flag not in apply_runs:
            errors.append(f"{name}:apply: must pass the {branch_label} branch pin to the runner")
    apply_fetch = [step for step in apply.get("steps", [])
                   if str(step.get("uses", "")).startswith("actions/download-artifact@")]
    if len(apply_fetch) != 1:
        errors.append(f"{name}:apply: must fetch exactly one artifact (the producing plan manifest)")
    else:
        fetch = apply_fetch[0]
        fetch_with = fetch.get("with", {})
        if fetch_with.get("name") != manifest:
            errors.append(f"{name}:apply: must fetch the {manifest} artifact")
        if "plan_run_id" not in str(fetch_with.get("run-id", "")):
            errors.append(f"{name}:apply: must fetch the artifact from the plan_run_id run")
        if fetch.get("continue-on-error") is True:
            errors.append(f"{name}:apply: the provenance fetch must fail the job, never continue-on-error")
    plan_uses = [step.get("uses", "") for step in plan.get("steps", [])]
    if not any(str(u).startswith("actions/upload-artifact@") for u in plan_uses):
        errors.append(f"{name}:plan: must upload the {manifest}.json run artifact")
    if any(str(step.get("uses", "")).startswith("actions/download-artifact@")
           for step in plan.get("steps", [])):
        errors.append(f"{name}:plan: must not fetch artifacts by run id (it produces the manifest)")
    plan_text = str(plan.get("steps", []))
    if manifest not in plan_text:
        errors.append(f"{name}:plan: must name the {manifest} artifact")
    uploads = [step for step in plan.get("steps", [])
               if str(step.get("uses", "")).startswith("actions/upload-artifact@")]
    if len(uploads) != 1 or uploads[0].get("with", {}).get("compression-level") != "0":
        errors.append(f"{name}:plan: must upload the manifest with stored ZIP entries")
    return errors


def staging_migrate_errors(workflow, name="staging-migrate.yml",
                           plan_env="staging-migrate-plan", apply_env="staging-migrate-apply",
                           plan_secret="TWO_BOT_STAGING_PLAN_DATABASE_URL",
                           migrator_secret="TWO_BOT_STAGING_MIGRATOR_DATABASE_URL",
                           host_input="staging_host", db_input="staging_database",
                           manifest="staging-migrate-manifest",
                           target_flag="--target staging", host_flag="--staging-host",
                           db_flag="--staging-database", other_host_flag="--production-host",
                           other_db_flag="--production-database",
                           other_plan_secret="TWO_BOT_PRODUCTION_PLAN_DATABASE_URL",
                           other_migrator_secret="TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL"):
    """Manual staging-only SQLx migration runner. Parametrized by name,
    environments and secret names so the production mirror pins the same shape.
    """
    return migrate_errors(workflow, name=name, plan_env=plan_env, apply_env=apply_env,
                          plan_secret=plan_secret, migrator_secret=migrator_secret,
                          host_input=host_input, db_input=db_input, manifest=manifest,
                          target_flag=target_flag, host_flag=host_flag, db_flag=db_flag,
                          other_host_flag=other_host_flag, other_db_flag=other_db_flag,
                          other_plan_secret=other_plan_secret,
                          other_migrator_secret=other_migrator_secret,
                          other_branch_flag="--production-branch-id")


def production_migrate_errors(workflow):
    """Production mirror of the migration-runner shape.

    Production carries its own PlanetScale branch pin
    (`production_branch_id` / `--production-branch-id`), mirroring staging
    with production names; the staging pin must never appear.
    """
    return migrate_errors(workflow, name="production-migrate.yml",
                          plan_env="production-migrate-plan", apply_env="production-migrate-apply",
                          plan_secret="TWO_BOT_PRODUCTION_PLAN_DATABASE_URL",
                          migrator_secret="TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL",
                          host_input="production_host", db_input="production_database",
                          manifest="production-migrate-manifest",
                          target_flag="--target production", host_flag="--production-host",
                          db_flag="--production-database", other_host_flag="--staging-host",
                          other_db_flag="--staging-database",
                          other_plan_secret="TWO_BOT_STAGING_PLAN_DATABASE_URL",
                          other_migrator_secret="TWO_BOT_STAGING_MIGRATOR_DATABASE_URL",
                          branch_input="production_branch_id",
                          branch_flag="--production-branch-id",
                          branch_label="production",
                          other_branch_flag="--staging-branch-id")


ROLLBACK_DRILL_ENV = {
    "STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}",
    "OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}",
    "CLOUDFLARE_API_TOKEN": "${{ secrets.STAGING_CLOUDFLARE_API_TOKEN }}",
    "CLOUDFLARE_ACCOUNT_ID": "${{ secrets.CLOUDFLARE_ACCOUNT_ID }}",
    "TARGET_VERSION": "${{ inputs.target_version }}",
    "STAGING_USE_RECEIPT": "${{ runner.temp }}/staging-worker-drill-use.ndjson",
}

ROLLBACK_DRILL_CHECKOUT = {
    "persist-credentials": "false",
    "fetch-depth": "1",
    "sparse-checkout-cone-mode": "false",
    "sparse-checkout": (
        "/scripts/build_identity.py\n"
        "/scripts/script_intake.py\n"
        "/scripts/staging_drill_use.py\n"
        "/scripts/staging_rollback_drill.py\n"
        "/scripts/staging_rollout.py\n"
        "/scripts/worker_container_rollback.py\n"
        "/wrangler/scripts/is-direct-invocation.mjs\n"
        "/wrangler/scripts/ownership-control-response.mjs\n"
        "/wrangler/scripts/ownership-control.mjs\n"
        "/wrangler/scripts/staging-use-pipeline.mjs\n"
        "/wrangler/scripts/staging-use.mjs\n"
    ),
}


def rollback_proof_job_errors(job, mode):
    """Pin the dispatcher/observer to reviewed tooling and the smallest token."""
    errors = []
    permissions = {"contents": "read"}
    env = {}
    if mode in ("run", "watch"):
        permissions["actions"] = "write" if mode == "run" else "read"
        env["GH_TOKEN"] = "${{ github.token }}"
    if mode in ("alert", "watch"):
        # The incident issue sink: the job token with issues: write, no secret.
        permissions["issues"] = "write"
        env["GITHUB_TOKEN"] = "${{ github.token }}"
    if job.get("permissions") != permissions or "environment" in job:
        errors.append(f"rollback proof {mode}: least-privilege token/environment changed")
    for key in ("env", "uses", "services", "container", "continue-on-error", "strategy", "concurrency"):
        if key in job:
            errors.append(f"rollback proof {mode}: must not set {key}")
    job_id = {"run": "proof", "watch": "rollback-proof-watch", "alert": "alert"}[mode]
    if not runner_allowed(job_id, job.get("runs-on")):
        errors.append(f"rollback proof {mode}: must use the explicit public-hosted runner")
    if str(job.get("timeout-minutes")) != ("80" if mode == "run" else "5"):
        errors.append(f"rollback proof {mode}: bounded job timeout changed")
    steps = job.get("steps") or []
    if len(steps) != (3 if mode == "run" else 2):
        return errors + [f"rollback proof {mode}: unexpected steps"]
    if any("if" in step for step in steps[:2]) or any("continue-on-error" in step for step in steps):
        errors.append(f"rollback proof {mode}: steps must run and fail closed")
    checkout, command = steps[:2]
    if (not str(checkout.get("uses") or "").startswith("actions/checkout@")
            or (checkout.get("with") or {}).get("persist-credentials") != "false"):
        errors.append(f"rollback proof {mode}: checkout must not persist credentials")
    run = f"python3 scripts/rollback_proof.py {mode}"
    if mode == "run":
        env["REQUESTED_SHA"] = "${{ inputs.sha }}"
        run += ' --sha "$REQUESTED_SHA" --evidence "$RUNNER_TEMP/proof.json"'
        upload = steps[2]
        upload_inputs = upload.get("with") or {}
        artifact_name = ("${{ github.run_attempt == '1' && 'staging-rollback-proof' || "
                         "format('staging-rollback-proof-attempt-{0}', github.run_attempt) }}")
        if (upload.get("if") != "${{ !cancelled() }}"
                or not str(upload.get("uses") or "").startswith("actions/upload-artifact@")
                or upload_inputs.get("name") != artifact_name
                or upload_inputs.get("path") != "${{ runner.temp }}/proof.json"
                or upload_inputs.get("if-no-files-found") != "error" or "overwrite" in upload_inputs):
            errors.append("rollback proof run: must upload a non-empty receipt without overwriting another attempt")
    if command.get("run") != run or command.get("env") != env:
        errors.append(f"rollback proof {mode}: only the reviewed script and bindings may run")
    return errors


def staging_rollback_drill_errors(workflow):
    """On-demand staging-only auto-rollback proof and optional Worker drill.

    The orchestrator must not hold staging-lifecycle while waiting for its child;
    only the manual Worker drill shares that lane. No production bindings.
    """
    name = "staging-rollback-drill.yml"
    errors = []
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must run only on manual dispatch")
    dispatch = on.get("workflow_dispatch") or {}
    inputs = dispatch.get("inputs") or {}
    if set(dispatch) != {"inputs"} or set(inputs) != {"target_version", "sha"}:
        errors.append(f"{name}: workflow_dispatch must carry exactly target_version and sha inputs")
    else:
        for input_name in ("target_version", "sha"):
            field = inputs[input_name] or {}
            if (field.get("type") != "string" or str(field.get("required")).lower() != "false"
                    or field.get("default") != ""):
                errors.append(f"{name}: {input_name} must be an optional empty string")
    if workflow.get("concurrency") != {"group": "staging-rollback-proof-${{ github.event_name }}", "cancel-in-progress": "false"}:
        errors.append(f"{name}: scheduled/manual wrappers must have separate groups outside staging-lifecycle")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"drill", "proof", "alert"}:
        errors.append(f"{name}: jobs must be exactly drill, proof and alert")
        return errors
    errors.extend(rollback_proof_job_errors(jobs["proof"], "run"))
    errors.extend(rollback_proof_job_errors(jobs["alert"], "alert"))
    if jobs["proof"].get("if") != "github.ref == 'refs/heads/main' && inputs.target_version == ''":
        errors.append(f"{name}: proof must run on main with no manual target")
    if jobs["alert"].get("needs") != "proof" or jobs["alert"].get("if") != "${{ !cancelled() && needs.proof.result == 'failure' }}":
        errors.append(f"{name}: alert must run on a failed proof only")
    job = jobs["drill"]
    if job.get("concurrency") != {"group": STAGING_LIFECYCLE_GROUP, "cancel-in-progress": "false", "queue": "max"}:
        errors.append(f"{name}:drill: must hold the canonical staging-lifecycle group without cancelling")
    if job.get("environment") != "staging":
        errors.append(f"{name}:drill: must stay scoped to the staging environment")
    if job.get("if") != ("github.ref == 'refs/heads/main' && github.event_name == 'workflow_dispatch' "
                         "&& inputs.target_version != ''"):
        errors.append(f"{name}:drill: must run only from main with a manual target")
    if not runner_allowed("drill", job.get("runs-on")):
        errors.append(f"{name}:drill: must use the explicit ubuntu-latest runner for job 'drill'")
    for key in ("env", "needs", "uses", "services", "container", "continue-on-error", "strategy"):
        if key in job:
            errors.append(f"{name}:drill: must not set {key} (bindings stay on the single Run step)")
    steps = job.get("steps") or []
    if len(steps) != 4 or any(key in step for step in steps[:3] for key in ("if", "continue-on-error")):
        errors.append(f"{name}:drill: must run checkout, setup-node, drill and evidence upload")
        return errors
    checkout, node, run, upload = steps
    checkout_for_marker_scan = checkout
    if checkout.get("with") == ROLLBACK_DRILL_CHECKOUT:
        # The exact checkout paths are data. Keep scanning every other field
        # for Wrangler invocations and the other forbidden markers.
        options = dict(ROLLBACK_DRILL_CHECKOUT)
        del options["sparse-checkout"]
        checkout_for_marker_scan = {**checkout, "with": options}
    else:
        errors.append(f"{name}:drill: must check out only the pinned runtime files")
    text = str({**job, "steps": [checkout_for_marker_scan, node, run, upload]}).lower().replace(" ", "")
    for marker in ("wrangler", "force", "production", "toJSON(secrets".lower(), "secrets["):
        if marker in text:
            errors.append(f"{name}:drill: must not contain {marker!r} (script-only, unforced, staging-only)")
    evidence = "${{ runner.temp }}/staging-rollback-drill-evidence.json"
    if (upload.get("with") or {}) != {
            "name": "staging-worker-rollback-drill",
            "path": evidence + "\n" + ROLLBACK_DRILL_ENV["STAGING_USE_RECEIPT"] + "\n",
            "if-no-files-found": "error", "retention-days": "14", "compression-level": "0"}:
        errors.append(f"{name}:drill: must retain drill and finite-use receipts together")
    if (upload.get("if") != "always()" or "continue-on-error" in upload
            or not str(upload.get("uses") or "").startswith("actions/upload-artifact@")
            or (upload.get("with") or {}).get("if-no-files-found") != "error"):
        errors.append(f"{name}:drill: must always upload evidence, failing on missing files")
    if not str(checkout.get("uses", "")).startswith("actions/checkout@") \
            or (checkout.get("with") or {}).get("persist-credentials") != "false":
        errors.append(f"{name}:drill: checkout must be pinned and must not persist credentials")
    if not str(node.get("uses", "")).startswith("actions/setup-node@"):
        errors.append(f"{name}:drill: second step must be the pinned setup-node")
    command = str(run.get("run", ""))
    if run.get("env") != ROLLBACK_DRILL_ENV:
        errors.append(f"{name}:drill: Run step must bind exactly the staging credentials, target and finite-use receipt")
    if ("scripts/staging_rollback_drill.py" not in command or '--target-version "$TARGET_VERSION"' not in command
            or "${{" in command or "uses" in run):
        errors.append(f"{name}:drill: Run step must call the script with the input via the environment only")
    return errors


CONTAINER_DRILL_ENV = {
    "STAGING_USE_RECEIPT": "${{ runner.temp }}/staging-container-drill-use.ndjson",
    "STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}",
    "OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}",
    "CLOUDFLARE_API_TOKEN": "${{ secrets.STAGING_CLOUDFLARE_API_TOKEN }}",
    "CLOUDFLARE_ACCOUNT_ID": "${{ secrets.CLOUDFLARE_ACCOUNT_ID }}",
    "BACKOUT_SOURCE_SHA": "${{ inputs.backout_source_sha }}",
    "BACKOUT_BUILD_ID": "${{ inputs.backout_build_id }}",
    "BACKOUT_IMAGE": "${{ inputs.backout_image }}",
    "BACKOUT_WORKER_VERSION": "${{ inputs.backout_worker_version }}",
    "BACKOUT_ROLLOUT_ID": "${{ inputs.backout_rollout_id }}",
    "BACKOUT_REVIEW_REF": "${{ inputs.backout_review_ref }}",
    "BACKOUT_STAGING_RUN_ID": "${{ inputs.backout_staging_run_id }}",
    "COMPATIBILITY_NOTE": "${{ inputs.compatibility_note }}",
    "SESSION_ATTESTATION": "${{ inputs.session_attestation }}",
}
# Dispatch input names are the full binding names lowercased
# (BACKOUT_SOURCE_SHA <- inputs.backout_source_sha, and so on).
CONTAINER_DRILL_INPUTS = {key.lower() for key in CONTAINER_DRILL_ENV if key not in
                          ("STAGING_USE_RECEIPT", "STAGING_WORKER_URL", "OWNERSHIP_CONTROL_TOKEN",
                           "CLOUDFLARE_API_TOKEN", "CLOUDFLARE_ACCOUNT_ID")}


def staging_container_drill_errors(workflow):
    """Manual staging-only reviewed-image container backout/restore drill.

    Dispatch-only with seven required backout pins, one required compatibility
    note and one optional session attestation. One job runs from main through the `staging`
    environment and holds the staging-lifecycle concurrency group (never
    cancelling), so a push deploy cannot interleave. Exactly five steps:
    pinned checkout, pinned setup-node, `npm ci` in wrangler/ (the repo-pinned
    wrangler binary the reviewed script drives for the full-container
    deploy), one Run step that passes every dispatch input through the
    environment (never an inline expression) to the reviewed script, and
    always-uploaded drill/finite-use evidence. All fourteen bindings are
    scoped to the Run step alone. No wrangler action, no
    inline deploy command, no force flag: the only deploy route is the
    script's pinned-binary full-container deploy of the validated image pin.
    """
    name = "staging-container-drill.yml"
    errors = []
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must be dispatch-only (no push/pull_request/schedule)")
    dispatch = on.get("workflow_dispatch") or {}
    inputs = dispatch.get("inputs") or {}
    if set(dispatch) != {"inputs"} or set(inputs) != CONTAINER_DRILL_INPUTS:
        errors.append(f"{name}: workflow_dispatch must carry exactly the backout pins, note and attestation")
    else:
        for key, field in inputs.items():
            field = field or {}
            if key == "session_attestation":
                if (field.get("type") != "string" or str(field.get("required")).lower() != "false"
                        or field.get("default") != ""):
                    errors.append(f"{name}: session_attestation must be optional with an empty default")
            elif (field.get("type") != "string" or str(field.get("required")).lower() != "true"
                    or "default" in field):
                errors.append(f"{name}: {key} must be a required string with no default (never latest)")
    if workflow.get("concurrency") != {"group": STAGING_LIFECYCLE_GROUP, "cancel-in-progress": "false", "queue": "max"}:
        errors.append(f"{name}: must hold the canonical staging-lifecycle group without cancelling")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"container-drill"}:
        errors.append(f"{name}: jobs must be exactly container-drill")
        return errors
    job = jobs["container-drill"]
    if job.get("environment") != "staging":
        errors.append(f"{name}:container-drill: must stay scoped to the staging environment")
    if job.get("if") != "github.ref == 'refs/heads/main'":
        errors.append(f"{name}:container-drill: must run only from main")
    if not runner_allowed("container-drill", job.get("runs-on")):
        errors.append(f"{name}:container-drill: must use the explicit ubuntu-latest runner for job 'container-drill'")
    for key in ("env", "needs", "uses", "services", "container", "continue-on-error", "strategy"):
        if key in job:
            errors.append(f"{name}:container-drill: must not set {key} (bindings stay on the single Run step)")
    steps = job.get("steps") or []
    if len(steps) != 5 or any(key in step for step in steps[:4] for key in ("if", "continue-on-error")):
        errors.append(f"{name}:container-drill: must run checkout, setup-node, npm ci, drill and evidence upload")
        return errors
    checkout, node, install, run, upload = steps
    evidence = "${{ runner.temp }}/staging-container-drill-evidence.json"
    if (upload.get("with") or {}) != {
            "name": "staging-container-drill-${{ github.run_id }}-${{ github.run_attempt }}",
            "path": evidence + "\n" + CONTAINER_DRILL_ENV["STAGING_USE_RECEIPT"] + "\n",
            "if-no-files-found": "error"}:
        errors.append(f"{name}:container-drill: must retain drill and finite-use receipts together")
    if (upload.get("if") != "always()" or "continue-on-error" in upload
            or not str(upload.get("uses") or "").startswith("actions/upload-artifact@")):
        errors.append(f"{name}:container-drill: must always upload evidence, failing on missing files")
    if not str(checkout.get("uses", "")).startswith("actions/checkout@") \
            or (checkout.get("with") or {}).get("persist-credentials") != "false":
        errors.append(f"{name}:container-drill: checkout must be pinned and must not persist credentials")
    if not str(node.get("uses", "")).startswith("actions/setup-node@"):
        errors.append(f"{name}:container-drill: second step must be the pinned setup-node")
    if install.get("run") != "npm ci" or install.get("working-directory") != "wrangler" \
            or "uses" in install:
        errors.append(f"{name}:container-drill: third step must be the repo-pinned wrangler install only")
    command = str(run.get("run", ""))
    if run.get("env") != CONTAINER_DRILL_ENV:
        errors.append(f"{name}:container-drill: Run step must bind exactly the staging bindings plus the pins")
    expected_flags = ['--backout-source-sha "$BACKOUT_SOURCE_SHA"',
                      '--backout-build-id "$BACKOUT_BUILD_ID"',
                      '--backout-image "$BACKOUT_IMAGE"',
                      '--backout-worker-version "$BACKOUT_WORKER_VERSION"',
                      '--backout-rollout-id "$BACKOUT_ROLLOUT_ID"',
                      '--backout-review-ref "$BACKOUT_REVIEW_REF"',
                      '--backout-staging-run-id "$BACKOUT_STAGING_RUN_ID"',
                      '--compatibility-note "$COMPATIBILITY_NOTE"',
                      '--session-attestation "$SESSION_ATTESTATION"']
    if ("scripts/staging_container_drill.py" not in command
            or any(flag not in command for flag in expected_flags)
            or "${{" in command or "uses" in run):
        errors.append(f"{name}:container-drill: Run step must call the script with the inputs via the environment only")
    text = str(steps).lower()
    for marker in ("wrangler-action", "wrangler deploy", "wrangler publish", "force",
                   "production", "tojson(secrets", "secrets["):
        if marker in text.replace(" ", ""):
            errors.append(f"{name}:container-drill: must not contain {marker!r} (script-only, unforced, staging-only)")
    return errors


EVENTS_READ_ENV = {
    "TWO_BOT_STAGING_EVENTS_RO_DATABASE_URL": "${{ secrets.TWO_BOT_STAGING_EVENTS_RO_DATABASE_URL }}",
    "STAGING_EVENTS_READ_EXPECTED_HOST": "${{ secrets.STAGING_EVENTS_READ_EXPECTED_HOST }}",
    "STAGING_FIXTURE_MEMBER_ID": "${{ secrets.STAGING_FIXTURE_MEMBER_ID }}",
    "WINDOW_START": "${{ inputs.window_start }}",
    "WINDOW_END": "${{ inputs.window_end }}",
    "RUN_ID": "${{ github.run_id }}",
}
EVENTS_READ_COMMAND = ('python3 scripts/staging_events_read.py --window-start "$WINDOW_START" '
                       '--window-end "$WINDOW_END" --output "staging-events-read-$RUN_ID.json"')
EVENTS_READ_PATHS = (
    "/scripts/staging_events_read.py",
    "/scripts/staging_automation_read_smoke.py",
    "/scripts/script_intake.py",
)


def staging_events_read_errors(workflow):
    """Manual staging-only read-only events read for the B2 soak.

    Dispatch-only with exactly two required string inputs, the UTC window. The
    fixture member is never an input and never a variable (a step's env block
    prints variable values on the public run page). The read-only database
    login, the independently pinned staging host and the fixture member are
    environment secrets. One job runs only from main
    through the `staging-events-read` environment, on the public-hosted runner for job
    `read`, with its own non-cancelling concurrency group and a 5 minute
    timeout. Exactly three unconditional steps: pinned checkout without
    persisted credentials, one Run step that passes the inputs through the
    environment (never an inline expression) to the reviewed script, and the
    14 day artifact upload of the sanitized file. All three environment
    secrets are scoped to that Run step alone. No wrangler, no
    production path, no `set -x`.
    """
    name = "staging-events-read.yml"
    errors = []
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent; secrets belong only on the Run step")
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must be dispatch-only (no push/pull_request/schedule)")
    dispatch = on.get("workflow_dispatch") or {}
    inputs = dispatch.get("inputs") or {}
    if set(dispatch) != {"inputs"} or set(inputs) != {"window_start", "window_end"}:
        errors.append(f"{name}: workflow_dispatch must carry exactly window_start and window_end")
    else:
        for key, field in inputs.items():
            field = field or {}
            if (field.get("type") != "string" or str(field.get("required")).lower() != "true"
                    or "default" in field):
                errors.append(f"{name}: {key} must be a required string with no default")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    if workflow.get("concurrency") != {"group": "staging-events-read", "cancel-in-progress": "false"}:
        errors.append(f"{name}: must use its own staging-events-read group without cancelling")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"read"}:
        errors.append(f"{name}: jobs must be exactly read")
        return errors
    job = jobs["read"]
    if job.get("environment") != "staging-events-read":
        errors.append(f"{name}:read: must read the staging-events-read Environment bindings")
    if job.get("if") != "github.ref == 'refs/heads/main'":
        errors.append(f"{name}:read: must run only from main")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:read: must keep contents:read only")
    if job.get("timeout-minutes") != "5":
        errors.append(f"{name}:read: timeout must stay 5 minutes")
    if not runner_allowed("read", job.get("runs-on")):
        errors.append(f"{name}:read: must use the explicit ubuntu-latest runner for job 'read'")
    for key in ("env", "needs", "uses", "services", "container", "continue-on-error", "strategy"):
        if key in job:
            errors.append(f"{name}:read: must not set {key} (bindings stay on the single Run step)")
    text = str(job).lower().replace(" ", "")
    for marker in ("wrangler", "production", "tojson(secrets", "secrets[", "set-x", "setx", "xtrace",
                   "vars.staging_fixture_member_id", "inputs.member", "inputs.fixture"):
        if marker in text:
            errors.append(f"{name}:read: must not contain {marker!r}")
    secrets = set(re.findall(r"secrets\.([a-z0-9_]+)", text))
    if secrets != {"two_bot_staging_events_ro_database_url", "staging_events_read_expected_host",
                   "staging_fixture_member_id"}:
        errors.append(f"{name}:read: must read exactly the three events-read secrets")
    if set(re.findall(r"inputs\.([a-z0-9_]+)", text)) != {"window_start", "window_end"}:
        errors.append(f"{name}:read: may reference only the two window inputs")
    steps = job.get("steps") or []
    if len(steps) != 3 or any(key in step for step in steps for key in ("if", "continue-on-error")):
        errors.append(f"{name}:read: must run exactly checkout, the read and the upload, unconditionally")
        return errors
    checkout, run, upload = steps
    if checkout.get("uses") != STAGING_CHECKOUT_USES or checkout.get("with") != {
            "persist-credentials": "false", "fetch-depth": "1", "sparse-checkout-cone-mode": "false",
            "sparse-checkout": "\n".join(EVENTS_READ_PATHS) + "\n"}:
        errors.append(f"{name}:read: checkout must use the workflow head and only the reader's files")
    if run.get("env") != EVENTS_READ_ENV:
        errors.append(f"{name}:read: Run step must bind exactly the three secrets, the two windows and the run id")
    if run.get("run") != EVENTS_READ_COMMAND or "uses" in run or "shell" in run:
        errors.append(f"{name}:read: Run step must call the script with the inputs via the environment only")
    if not str(upload.get("uses", "")).startswith("actions/upload-artifact@") or upload.get("with") != {
            "name": "staging-events-read-${{ github.run_id }}",
            "path": "staging-events-read-${{ github.run_id }}.json",
            "if-no-files-found": "error", "retention-days": "14"}:
        errors.append(f"{name}:read: must upload only the run's json for 14 days and fail if absent")
    return errors


PRIVACY_VERIFY_READ_ENV = {
    "TWO_BOT_STAGING_PRIVACY_RO_DATABASE_URL": "${{ secrets.TWO_BOT_STAGING_PRIVACY_RO_DATABASE_URL }}",
    "STAGING_PRIVACY_VERIFY_EXPECTED_HOST": "${{ secrets.STAGING_PRIVACY_VERIFY_EXPECTED_HOST }}",
    "STAGING_FIXTURE_MEMBER_ID": "${{ secrets.STAGING_FIXTURE_MEMBER_ID }}",
    "STAGING_PRIVACY_VERIFY_H_GUILD_ID": "${{ secrets.STAGING_PRIVACY_VERIFY_H_GUILD_ID }}",
    "GUILD": "${{ inputs.guild }}",
    "RUN_ID": "${{ github.run_id }}",
}
PRIVACY_VERIFY_READ_COMMAND = ('python3 scripts/staging_privacy_verify_read.py --guild "$GUILD" '
                               '--output "staging-privacy-verify-read-$RUN_ID.json"')
PRIVACY_VERIFY_READ_PATHS = (
    "/scripts/staging_privacy_verify_read.py",
    "/scripts/staging_automation_read_smoke.py",
    "/scripts/script_intake.py",
)


def staging_privacy_verify_read_errors(workflow):
    """Manual staging-only read-only privacy verification read for one fixture pair.

    Dispatch-only with exactly one required choice input, the guild alias
    (`g` or `h`, no default). The fixture member is never an input and never
    a variable (a step's env block prints variable values on the public run
    page); the H guild pin is likewise a secret, never a variable. The
    read-only database login, the independently pinned staging host, the
    fixture member and the H pin are environment secrets. One job runs only
    from main through the `staging-privacy-verify-read` environment, on the
    public-hosted runner for job `read`, with its own non-cancelling concurrency
    group and a 5 minute timeout. Exactly three unconditional steps: pinned
    checkout without persisted credentials, one Run step that passes the
    input through the environment (never an inline expression) to the
    reviewed script, and the 14 day artifact upload of the sanitized file.
    All four environment secrets are scoped to that Run step alone. No
    wrangler, no production path, no `set -x`.
    """
    name = "staging-privacy-verify-read.yml"
    errors = []
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent; secrets belong only on the Run step")
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must be dispatch-only (no push/pull_request/schedule)")
    dispatch = on.get("workflow_dispatch") or {}
    inputs = dispatch.get("inputs") or {}
    if set(dispatch) != {"inputs"} or set(inputs) != {"guild"}:
        errors.append(f"{name}: workflow_dispatch must carry exactly the guild alias input")
    else:
        guild = inputs.get("guild") or {}
        if (guild.get("type") != "choice" or set(guild.get("options") or []) != {"g", "h"}
                or str(guild.get("required")).lower() != "true" or "default" in guild):
            errors.append(f"{name}: guild must be a required g/h choice with no default")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    if workflow.get("concurrency") != {"group": "staging-privacy-verify-read", "cancel-in-progress": "false"}:
        errors.append(f"{name}: must use its own staging-privacy-verify-read group without cancelling")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"read"}:
        errors.append(f"{name}: jobs must be exactly read")
        return errors
    job = jobs["read"]
    if job.get("environment") != "staging-privacy-verify-read":
        errors.append(f"{name}:read: must read the staging-privacy-verify-read Environment bindings")
    if job.get("if") != "github.ref == 'refs/heads/main'":
        errors.append(f"{name}:read: must run only from main")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:read: must keep contents:read only")
    if job.get("timeout-minutes") != "5":
        errors.append(f"{name}:read: timeout must stay 5 minutes")
    if not runner_allowed("read", job.get("runs-on")):
        errors.append(f"{name}:read: must use the explicit ubuntu-latest runner for job 'read'")
    for key in ("env", "needs", "uses", "services", "container", "continue-on-error", "strategy"):
        if key in job:
            errors.append(f"{name}:read: must not set {key} (bindings stay on the single Run step)")
    text = str(job).lower().replace(" ", "")
    for marker in ("wrangler", "production", "tojson(secrets", "secrets[", "set-x", "setx", "xtrace",
                   "vars.staging_fixture_member_id", "vars.staging_privacy_verify_h_guild_id",
                   "inputs.member", "inputs.fixture"):
        if marker in text:
            errors.append(f"{name}:read: must not contain {marker!r}")
    secrets = set(re.findall(r"secrets\.([a-z0-9_]+)", text))
    if secrets != {"two_bot_staging_privacy_ro_database_url", "staging_privacy_verify_expected_host",
                   "staging_fixture_member_id", "staging_privacy_verify_h_guild_id"}:
        errors.append(f"{name}:read: must read exactly the four privacy-verify secrets")
    if set(re.findall(r"inputs\.([a-z0-9_]+)", text)) != {"guild"}:
        errors.append(f"{name}:read: may reference only the guild input")
    steps = job.get("steps") or []
    if len(steps) != 3 or any(key in step for step in steps for key in ("if", "continue-on-error")):
        errors.append(f"{name}:read: must run exactly checkout, the read and the upload, unconditionally")
        return errors
    checkout, run, upload = steps
    # Pin the exact sparse paths at the immutable workflow head before secrets bind.
    if checkout.get("uses") != STAGING_CHECKOUT_USES or checkout.get("with") != {
            "persist-credentials": "false", "fetch-depth": "1", "sparse-checkout-cone-mode": "false",
            "sparse-checkout": "\n".join(PRIVACY_VERIFY_READ_PATHS) + "\n"}:
        errors.append(f"{name}:read: checkout must be shallow, non-persisting and use the workflow head "
                      "with only the reader's files")
    if run.get("env") != PRIVACY_VERIFY_READ_ENV:
        errors.append(f"{name}:read: Run step must bind exactly the four secrets, the guild and the run id")
    if run.get("run") != PRIVACY_VERIFY_READ_COMMAND or "uses" in run or "shell" in run:
        errors.append(f"{name}:read: Run step must call the script with the input via the environment only")
    if not str(upload.get("uses", "")).startswith("actions/upload-artifact@") or upload.get("with") != {
            "name": "staging-privacy-verify-read-${{ github.run_id }}",
            "path": "staging-privacy-verify-read-${{ github.run_id }}.json",
            "if-no-files-found": "error", "retention-days": "14"}:
        errors.append(f"{name}:read: must upload only the run's json for 14 days and fail if absent")
    return errors


CENSUS_ENV = {
    "TWO_BOT_STAGING_PLAN_DATABASE_URL": "${{ secrets.TWO_BOT_STAGING_PLAN_DATABASE_URL }}",
    "TWO_BOT_STAGING_HOST": "${{ vars.TWO_BOT_STAGING_HOST }}",
    "TWO_BOT_STAGING_DATABASE": "${{ vars.TWO_BOT_STAGING_DATABASE }}",
    "TWO_BOT_STAGING_BRANCH_ID": "${{ vars.TWO_BOT_STAGING_BRANCH_ID }}",
}
CENSUS_COMMAND = "set -o pipefail\npython3 scripts/staging_retention_census.py\n"


def staging_retention_census_errors(workflow):
    """Manual staging-only read-only event-store retention census.

    Dispatch-only with no inputs. One job runs only from main through the
    existing no-reviewer `staging-migrate-plan` environment (the plan
    binding's login holds only two_bot_migrator_ro), on the public-hosted runner
    for job `census`, with its own non-cancelling concurrency group and a
    30 minute timeout covering the script's single ~900 s in-job sleep.
    Exactly two unconditional steps: pinned checkout of the census script
    without persisted credentials, and one bash Run step that calls it with
    the secret plus the three non-secret staging pins via the environment
    only. Log only, no artifact upload: counts, digests and timestamps
    never leave the run log and summary. No wrangler, no production path,
    no apply route, no `set -x`.
    """
    name = "staging-retention-census.yml"
    errors = []
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent; bindings belong only on the Run step")
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must be dispatch-only (no push/pull_request/schedule)")
    elif on.get("workflow_dispatch") not in (None, {}, ""):
        errors.append(f"{name}: workflow_dispatch must take no inputs")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    if workflow.get("concurrency") != {"group": "staging-retention-census", "cancel-in-progress": "false"}:
        errors.append(f"{name}: must use its own staging-retention-census group without cancelling")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"census"}:
        errors.append(f"{name}: jobs must be exactly census")
        return errors
    job = jobs["census"]
    if job.get("environment") != "staging-migrate-plan":
        errors.append(f"{name}:census: must read the staging-migrate-plan Environment binding")
    if job.get("if") != "github.ref == 'refs/heads/main'":
        errors.append(f"{name}:census: must run only from main")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:census: must keep contents:read only")
    if job.get("timeout-minutes") != "30":
        errors.append(f"{name}:census: timeout must stay 30 minutes")
    if not runner_allowed("census", job.get("runs-on")):
        errors.append(f"{name}:census: must use the explicit ubuntu-latest runner for job 'census'")
    for key in ("env", "needs", "uses", "services", "container", "continue-on-error", "strategy"):
        if key in job:
            errors.append(f"{name}:census: must not set {key} (bindings stay on the single Run step)")
    text = str(job).lower().replace(" ", "")
    for marker in ("wrangler", "production", "tojson(secrets", "secrets[", "set-x", "setx", "xtrace",
                   "inputs.", "migrator_database_url", "--apply", "upload-artifact",
                   "download-artifact", "createextension"):
        if marker in text:
            errors.append(f"{name}:census: must not contain {marker!r}")
    secrets = set(re.findall(r"secrets\.([a-z0-9_]+)", text))
    if secrets != {"two_bot_staging_plan_database_url"}:
        errors.append(f"{name}:census: must read exactly the plan-database secret")
    steps = job.get("steps") or []
    if len(steps) != 2 or any(key in step for step in steps for key in ("if", "continue-on-error")):
        errors.append(f"{name}:census: must run exactly checkout and the census, unconditionally")
        return errors
    checkout, run = steps
    # Scoped to the Run step: the explicit ubuntu-latest runner names its own
    # Runner selectors must not count as census pins.
    if set(re.findall(r"vars\.([a-z0-9_]+)", str(run).lower())) != {"two_bot_staging_host",
                                                                   "two_bot_staging_database",
                                                                   "two_bot_staging_branch_id"}:
        errors.append(f"{name}:census: Run step may reference only the three staging pins")
    if checkout != {
        "uses": STAGING_CHECKOUT_USES,
        "with": {
            "persist-credentials": "false",
            "fetch-depth": "1",
            "sparse-checkout": "/scripts/staging_retention_census.py",
            "sparse-checkout-cone-mode": "false",
        },
    }:
        errors.append(f"{name}:census: checkout must use the pinned action and materialize only the census script "
                      "at the dispatch SHA, shallow and without persisted credentials")
    if run.get("env") != CENSUS_ENV:
        errors.append(f"{name}:census: Run step must bind exactly the plan secret and the three pins")
    if run.get("run") != CENSUS_COMMAND or "uses" in run or run.get("shell") != "bash":
        errors.append(f"{name}:census: Run step must call the script over bash with pipefail")
    return errors


FIXTURE_CENSUS_COMMAND = ("set -o pipefail\n"
                          "python3 scripts/staging_retention_census.py fixture-scope\n")


def staging_recovery_capture_errors(workflow):
    name = "staging-recovery-capture"
    recipient = {"description": "Base64 DER public certificate for the encrypted recovery inventory",
                 "required": "true", "type": "string"}
    capture = {
        "if": "github.ref == 'refs/heads/main'",
        "permissions": {"contents": "read"},
        "environment": "staging-migrate-plan",
        "runs-on": PUBLIC_RUNNER,
        "timeout-minutes": "5",
        "steps": [
            {"uses": STAGING_CHECKOUT_USES, "with": {
                "persist-credentials": "false",
                "fetch-depth": "1",
                "sparse-checkout-cone-mode": "false",
                "sparse-checkout": (
                    "/scripts/staging_recovery_capture.py\n"
                    "/scripts/staging_retention_census.py\n"
                    "/scripts/staging_recovery_inventory.sql\n"
                    "/sql/database_role_matrix.sql\n"
                ),
            }},
            {"env": {**CENSUS_ENV, "RECOVERY_RECIPIENT": "${{ inputs.recipient_certificate }}"},
             "run": "python3 scripts/staging_recovery_capture.py"},
            {"uses": STAGING_UPLOAD_USES,
             "with": {"name": name, "path": "staging-recovery.cms",
                      "if-no-files-found": "error", "retention-days": "14"}},
        ],
    }
    expected = {"name": name, "on": {"workflow_dispatch": {"inputs": {"recipient_certificate": recipient}}},
                "permissions": {}, "concurrency": {"group": name, "cancel-in-progress": "false"},
                "jobs": {"capture": capture}}
    return [] if workflow == expected else [f"{name}.yml: read-only capture shape changed"]


def staging_fixture_census_errors(workflow):
    """Manual staging-only read-only point-in-time fixture-scope census.

    Dispatch-only with no inputs. One job runs only from main through the
    existing no-reviewer `staging-migrate-plan` environment (the plan
    binding's login holds only two_bot_migrator_ro), on the public-hosted runner
    for job `fixture-census`, with its own non-cancelling concurrency group
    and a 10 minute timeout (no in-job sleep: one observation instant).
    Exactly two unconditional steps: pinned checkout without persisted
    credentials, and one bash Run step that calls the reviewed script in
    fixture-scope mode with the secret plus the three non-secret staging
    pins via the environment only. Log only, no artifact upload: counts,
    digests and the observation timestamp never leave the run log and
    summary. No wrangler, no production path, no apply route, no `set -x`,
    no seed or purge route.
    """
    name = "staging-fixture-census.yml"
    errors = []
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent; bindings belong only on the Run step")
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must be dispatch-only (no push/pull_request/schedule)")
    elif on.get("workflow_dispatch") not in (None, {}, ""):
        errors.append(f"{name}: workflow_dispatch must take no inputs")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    if workflow.get("concurrency") != {"group": "staging-fixture-census", "cancel-in-progress": "false"}:
        errors.append(f"{name}: must use its own staging-fixture-census group without cancelling")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"fixture-census"}:
        errors.append(f"{name}: jobs must be exactly fixture-census")
        return errors
    job = jobs["fixture-census"]
    if job.get("environment") != "staging-migrate-plan":
        errors.append(f"{name}:fixture-census: must read the staging-migrate-plan Environment binding")
    if job.get("if") != "github.ref == 'refs/heads/main'":
        errors.append(f"{name}:fixture-census: must run only from main")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:fixture-census: must keep contents:read only")
    if job.get("timeout-minutes") != "10":
        errors.append(f"{name}:fixture-census: timeout must stay 10 minutes")
    if not runner_allowed("fixture-census", job.get("runs-on")):
        errors.append(f"{name}:fixture-census: must use the explicit ubuntu-latest runner for job 'fixture-census'")
    for key in ("env", "needs", "uses", "services", "container", "continue-on-error", "strategy"):
        if key in job:
            errors.append(f"{name}:fixture-census: must not set {key} (bindings stay on the single Run step)")
    text = str(job).lower().replace(" ", "")
    for marker in ("wrangler", "production", "tojson(secrets", "secrets[", "set-x", "setx", "xtrace",
                   "inputs.", "migrator_database_url", "--apply", "upload-artifact",
                   "download-artifact", "createextension"):
        if marker in text:
            errors.append(f"{name}:fixture-census: must not contain {marker!r}")
    secrets = set(re.findall(r"secrets\.([a-z0-9_]+)", text))
    if secrets != {"two_bot_staging_plan_database_url"}:
        errors.append(f"{name}:fixture-census: must read exactly the plan-database secret")
    steps = job.get("steps") or []
    if len(steps) != 2 or any(key in step for step in steps for key in ("if", "continue-on-error")):
        errors.append(f"{name}:fixture-census: must run exactly checkout and the census, unconditionally")
        return errors
    checkout, run = steps
    # Scoped to the Run step: the explicit ubuntu-latest runner names its own
    # Runner selectors must not count as census pins.
    if set(re.findall(r"vars\.([a-z0-9_]+)", str(run).lower())) != {"two_bot_staging_host",
                                                                   "two_bot_staging_database",
                                                                   "two_bot_staging_branch_id"}:
        errors.append(f"{name}:fixture-census: Run step may reference only the three staging pins")
    checkout_inputs = {
        "persist-credentials": "false",
        "fetch-depth": "1",
        "sparse-checkout": "/scripts/staging_retention_census.py",
        "sparse-checkout-cone-mode": "false",
    }
    if not str(checkout.get("uses", "")).startswith("actions/checkout@") or checkout.get("with") != checkout_inputs:
        errors.append(f"{name}:fixture-census: checkout must be pinned, shallow, limited to the census script, "
                      "and must not persist credentials")
    if run.get("env") != CENSUS_ENV:
        errors.append(f"{name}:fixture-census: Run step must bind exactly the plan secret and the three pins")
    if run.get("run") != FIXTURE_CENSUS_COMMAND or "uses" in run or run.get("shell") != "bash":
        errors.append(f"{name}:fixture-census: Run step must call the script in fixture-scope mode over bash with pipefail")
    return errors


MCP_PROVEOUT_ENV = {
    "STAGING_MCP_TOKEN": "${{ secrets.STAGING_MCP_TOKEN }}",
    "STAGING_MCP_URL": "https://two-bot-next-staging.5150.workers.dev/mcp",
    "RUN_ID": "${{ github.run_id }}",
}
MCP_PROVEOUT_COMMAND = ('python3 scripts/staging_mcp_proveout.py '
                        '--output "staging-mcp-proveout-$RUN_ID.json"')


def staging_mcp_proveout_errors(workflow):
    """Manual MCP proof inside a finite, fully serialized staging window.

    The unchanged read-only MCP command holds only its bearer. Separate pinned
    control steps begin/ready and finish under the same workflow lock, with
    fail-closed receipts even after acquisition/probe failure. Native expiry
    remains the cancellation/runner-loss backstop, not an Actions cleanup promise.
    """
    name = "staging-mcp-proveout.yml"
    errors = []
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent; secrets belong only on the Run step")
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must be dispatch-only (no push/pull_request/schedule)")
    elif on.get("workflow_dispatch") not in (None, {}, ""):
        errors.append(f"{name}: workflow_dispatch must take no inputs")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    if workflow.get("concurrency") != {"group": "staging-lifecycle", "cancel-in-progress": "false", "queue": "max"}:
        errors.append(f"{name}: must hold the canonical staging-lifecycle group without cancelling")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"proveout"}:
        errors.append(f"{name}: jobs must be exactly proveout")
        return errors
    job = jobs["proveout"]
    if job.get("environment") != "staging":
        errors.append(f"{name}:proveout: must read the staging Environment binding for STAGING_MCP_TOKEN")
    if job.get("if") != "github.ref == 'refs/heads/main'":
        errors.append(f"{name}:proveout: must run only from main")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:proveout: must keep contents:read only")
    if job.get("timeout-minutes") != "10":
        errors.append(f"{name}:proveout: timeout must stay 10 minutes")
    if not runner_allowed("proveout", job.get("runs-on")):
        errors.append(f"{name}:proveout: must use the explicit ubuntu-latest runner for job 'proveout'")
    for key in ("env", "needs", "uses", "services", "container", "continue-on-error", "strategy", "concurrency"):
        if key in job:
            errors.append(f"{name}:proveout: must not set {key} (credentials stay step-local; no nested lock)")
    control_env = {"STAGING_WORKER_URL": "https://two-bot-next-staging.5150.workers.dev",
                   "OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}
    start_path = "${{ runner.temp }}/staging-use-mcp-start.jsonl"
    stop_path = "${{ runner.temp }}/staging-use-mcp-stop.jsonl"
    cleanup_if = "always() && steps.use.outputs.expires_at != ''"
    expected = [
        {"uses": STAGING_CHECKOUT_USES,
         "with": {
             "persist-credentials": "false", "fetch-depth": "1",
             "sparse-checkout-cone-mode": "false",
             "sparse-checkout": (
                 "/scripts/script_intake.py\n"
                 "/scripts/staging_mcp_proveout.py\n"
                 "/wrangler/scripts/is-direct-invocation.mjs\n"
                 "/wrangler/scripts/ownership-control-response.mjs\n"
                 "/wrangler/scripts/staging-use-pipeline.mjs\n"
                 "/wrangler/scripts/staging-use.mjs\n"
             ),
         }},
        {"uses": STAGING_SETUP_NODE_USES,
         "with": {"node-version": "22", "package-manager-cache": "false"}},
        {"id": "use", "env": {**control_env, "STAGING_USE_MINUTES": "15",
                                "STAGING_USE_RECEIPT": start_path},
         "run": "node wrangler/scripts/staging-use-pipeline.mjs begin"},
        staging_receipt_upload("mcp", "start", start_path),
        {"env": MCP_PROVEOUT_ENV, "run": MCP_PROVEOUT_COMMAND},
        {"if": cleanup_if, "env": {**control_env,
            "STAGING_USE_EXPIRES_AT": "${{ steps.use.outputs.expires_at }}",
            "STAGING_USE_RECEIPT": stop_path},
         "run": "node wrangler/scripts/staging-use-pipeline.mjs finish"},
        {**staging_receipt_upload("mcp", "stop", stop_path), "if": cleanup_if},
        {"if": "always()", "uses": "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
         "with": {"name": "staging-mcp-proveout-${{ github.run_id }}",
                  "path": "staging-mcp-proveout-${{ github.run_id }}.json",
                  "if-no-files-found": "error", "retention-days": "14"}},
    ]
    steps = job.get("steps") or []
    if len(steps) != len(expected):
        errors.append(f"{name}:proveout: must run exactly checkout, setup-node, begin, start receipt, "
                      "MCP probe, finish, stop receipt and proof upload")
    for index, (step, wanted) in enumerate(zip(steps, expected)):
        if {key: value for key, value in step.items() if key != "name"} != wanted:
            errors.append(f"{name}:proveout: step {index + 1} must retain its exact bounded lifecycle, "
                          "credential isolation and evidence contract")
    return errors


OWNERSHIP_STATUS_ENV = {
    "STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}",
    "OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}",
}


def staging_ownership_status_errors(workflow):
    """Pin the legacy ownership GET and the optional protected inventory."""
    name = "staging-ownership-status.yml"
    errors = []
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent; secrets belong only on the Run steps")
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must be dispatch-only (no push/pull_request/schedule)")
    else:
        dispatch = on.get("workflow_dispatch") or {}
        inputs = dispatch.get("inputs") or {}
        inventory = inputs.get("inventory") or {}
        plan = inputs.get("plan_run_id") or {}
        if (set(dispatch) != {"inputs"} or set(inputs) != {"inventory", "plan_run_id"}
                or set(plan) != {"description", "type", "required"}
                or plan.get("type") != "string" or plan.get("required") != "false"
                or set(inventory) != {"description", "type", "required", "default"}
                or inventory.get("type") != "boolean" or inventory.get("required") != "false"
                or inventory.get("default") != "false"):
            errors.append(f"{name}: dispatch must take only the optional inventory switch and plan run ID")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    if workflow.get("concurrency") != {"group": "staging-ownership-status", "cancel-in-progress": "false"}:
        errors.append(f"{name}: must use its own staging-ownership-status group without cancelling")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"status", "inventory"}:
        errors.append(f"{name}: jobs must be exactly status and inventory")
        return errors
    inventory = Path(__file__).with_name("fixtures") / "staging_recovery_status_workflow.json"
    if jobs["inventory"] != json.loads(inventory.read_text()):
        errors.append(f"{name}: inventory must retain its protected read scope, exact steps and receipt")
    job = jobs["status"]
    if job.get("name") != "staging ownership status (read-only)":
        errors.append(f"{name}:status: job name must stay read-only")
    if job.get("environment") != "staging":
        errors.append(f"{name}:status: must read only the staging Environment binding")
    if job.get("if") != "github.ref == 'refs/heads/main' && !inputs.inventory && inputs.plan_run_id == ''":
        errors.append(f"{name}:status: must run only from main for ownership-only dispatches")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:status: must keep contents:read only")
    if job.get("timeout-minutes") != "10":
        errors.append(f"{name}:status: timeout must stay 10 minutes")
    if job.get("defaults") != {"run": {"working-directory": "wrangler"}}:
        errors.append(f"{name}:status: must run steps from the wrangler directory")
    if not runner_allowed("status", job.get("runs-on")):
        errors.append(f"{name}:status: must use the explicit ubuntu-latest runner for job 'status'")
    for key in ("env", "needs", "uses", "services", "container", "continue-on-error", "strategy"):
        if key in job:
            errors.append(f"{name}:status: must not set {key} (bindings stay on the Run steps)")
    text = str(job).lower().replace(" ", "")
    for marker in ("wrangler-action", "wranglerdeploy", "wranglerpublish", "production",
                   "cloudflare_api_token", "cloudflare_account_id", "tojson(secrets", "secrets[",
                   "set-x", "setx", "xtrace", "takeover", "fence", "transition"):
        if marker in text:
            errors.append(f"{name}:status: must not contain {marker!r}")
    secrets = set(re.findall(r"secrets\.([a-z0-9_]+)", text))
    if secrets != {"staging_ownership_control_token"}:
        errors.append(f"{name}:status: must read exactly the staging ownership-control secret")
    if "vars.staging_worker_url" not in text:
        errors.append(f"{name}:status: must read the staging Worker URL variable")
    steps = job.get("steps") or []
    if len(steps) != 4 or any(key in step for step in steps for key in ("if", "continue-on-error")):
        errors.append(f"{name}:status: must run exactly checkout, setup-node, preflight and the read, unconditionally")
        return errors
    checkout, node, preflight, run = steps
    if not str(checkout.get("uses", "")).startswith("actions/checkout@") \
            or (checkout.get("with") or {}).get("persist-credentials") != "false" \
            or (checkout.get("with") or {}).get("fetch-depth") != "1":
        errors.append(f"{name}:status: checkout must be pinned, shallow and must not persist credentials")
    if not str(node.get("uses", "")).startswith("actions/setup-node@"):
        errors.append(f"{name}:status: second step must be the pinned setup-node")
    if preflight.get("env") != OWNERSHIP_STATUS_ENV \
            or str(preflight.get("run", "")).strip() != "node scripts/ownership-control.mjs preflight":
        errors.append(f"{name}:status: preflight must bind exactly the staging pair and run the preflight")
    if run.get("env") != OWNERSHIP_STATUS_ENV or "uses" in run:
        errors.append(f"{name}:status: read step must bind exactly the staging pair via the environment only")
    command = str(run.get("run", ""))
    if "node scripts/staging-ownership-status.mjs" not in command or "${{" in command:
        errors.append(f"{name}:status: read step must call the reviewed status script without inline expressions")
    if '{"owner_id","observed_at"}' not in command.replace(" ", ""):
        errors.append(f"{name}:status: read step must validate the allowlisted owner/timestamp output")
    return errors


# Pinned central gradual-promote action. Every error-rate input stays explicit so a central
# default change cannot silently widen the gate.
GRADUAL_PROOF_ACTION = ("TogetherWeOwn/.github/actions/gradual-promote"
                        "@8059ac2b121b63443db656b1e10e927b8af8133c")
GRADUAL_PROOF_WORKER = "two-bot-next-gradual-proof"
GRADUAL_PROOF_WITH = {
    "worker-name": GRADUAL_PROOF_WORKER,
    "version-tag": "${{ inputs.candidate_tag }}",
    "domain": "${{ inputs.domain }}",
    "api-token": "${{ secrets.STAGING_CLOUDFLARE_API_TOKEN }}",
    "account-id": "${{ secrets.CLOUDFLARE_ACCOUNT_ID }}",
    "allow-indexable": "false",
    "error-rate-gate": "true",
    "error-rate-threshold": "0.05",
    "error-rate-min-requests": "20",
    "error-rate-window-minutes": "10",
    "error-rate-soak-seconds": "60",
}


def gradual_promote_proof_errors(workflow):
    """Manual gradual-promote proof caller (passive until the fixture lands).

    Dispatch-only with exactly the mode, confirm_worker, candidate_tag and
    domain inputs. One job runs only from main through the `staging`
    environment (staging credentials only; production secret names never
    appear), on the public-hosted runner for job `proof`, with its own
    non-cancelling concurrency group and a 30 minute timeout. Exactly five
    steps: pinned checkout, pinned setup-node, the target-lock step (which
    refuses before any Cloudflare call until the synthetic fixture lands),
    the pinned central action with every error-rate input explicit, and the
    always() evidence upload. No wrangler, no production path, no `set -x`.
    """
    name = "gradual-promote-proof.yml"
    errors = []
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent")
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must be dispatch-only (no push/pull_request/schedule)")
    else:
        dispatch = on.get("workflow_dispatch") or {}
        inputs = dispatch.get("inputs") or {}
        if set(dispatch) != {"inputs"} or set(inputs) != {"mode", "confirm_worker", "candidate_tag", "domain"}:
            errors.append(f"{name}: workflow_dispatch must carry exactly mode, confirm_worker, candidate_tag and domain")
        else:
            mode = inputs.get("mode") or {}
            if (mode.get("type") != "choice"
                    or set(mode.get("options") or []) != {"success", "rollback"}
                    or mode.get("default") != "success"):
                errors.append(f"{name}: mode must be success/rollback defaulting to success")
            for key in ("confirm_worker", "candidate_tag", "domain"):
                field = inputs.get(key) or {}
                if (field.get("type") != "string"
                        or str(field.get("required")).lower() != "true"
                        or "default" in field):
                    errors.append(f"{name}: {key} must be a required string with no default")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    if workflow.get("concurrency") != {"group": "gradual-promote-proof", "cancel-in-progress": "false"}:
        errors.append(f"{name}: must use its own gradual-promote-proof group without cancelling")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"proof"}:
        errors.append(f"{name}: jobs must be exactly proof")
        return errors
    job = jobs["proof"]
    if "needs" in job:
        errors.append(f"{name}: proof must not depend on another job")
    if job.get("name") != "gradual-promote-proof":
        errors.append(f"{name}:proof: job name must stay gradual-promote-proof")
    if job.get("if") != "github.ref == 'refs/heads/main'":
        errors.append(f"{name}:proof: must run only from main")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:proof: must keep contents:read only")
    if job.get("environment") != "staging":
        errors.append(f"{name}:proof: must read only the staging Environment binding")
    if job.get("timeout-minutes") != "30":
        errors.append(f"{name}:proof: timeout must stay 30 minutes")
    if not runner_allowed("proof", job.get("runs-on")):
        errors.append(f"{name}:proof: must use the explicit ubuntu-latest runner for job 'proof'")
    for key in ("env", "uses", "services", "container", "continue-on-error", "strategy"):
        if key in job:
            errors.append(f"{name}:proof: must not set {key}")
    steps = job.get("steps") or []
    if len(steps) != 5:
        errors.append(f"{name}:proof: must run exactly checkout, setup-node, target lock, the pinned action and the upload")
        return errors
    checkout, node, guard, gradual, upload = steps
    for step, label in ((checkout, "checkout"), (node, "setup-node"),
                        (guard, "target-lock"), (gradual, "central action")):
        if "if" in step:
            errors.append(f"{name}:proof: {label} step must not set if (fail closed)")
        if "continue-on-error" in step:
            errors.append(f"{name}:proof: {label} step must not set continue-on-error (fail closed)")
    if "continue-on-error" in upload:
        errors.append(f"{name}:proof: upload step must not set continue-on-error (fail closed)")
    if not str(checkout.get("uses", "")).startswith("actions/checkout@") \
            or (checkout.get("with") or {}).get("persist-credentials") != "false" \
            or (checkout.get("with") or {}).get("fetch-depth") != "1":
        errors.append(f"{name}:proof: checkout must be pinned, shallow and must not persist credentials")
    if not str(node.get("uses", "")).startswith("actions/setup-node@"):
        errors.append(f"{name}:proof: second step must be the pinned setup-node")
    guard_env = guard.get("env") or {}
    if guard_env != {"CONFIRM_WORKER": "${{ inputs.confirm_worker }}",
                     "CANDIDATE_TAG": "${{ inputs.candidate_tag }}",
                     "PROOF_DOMAIN": "${{ inputs.domain }}",
                     "RUN_MODE": "${{ inputs.mode }}"}:
        errors.append(f"{name}:proof: target-lock step must bind exactly the four dispatch inputs via env")
    guard_run = str(guard.get("run") or "")
    if guard.get("shell") != "bash" or "set -euo pipefail" not in guard_run:
        errors.append(f"{name}:proof: target-lock step must run fail-closed bash")
    for needle in (GRADUAL_PROOF_WORKER, "passive", "No Cloudflare call",
                     "${#CANDIDATE_TAG}", "-gt 128",
                     "two-bot-next-gradual-proof.*.*.workers.dev",
                     "single-label synthetic host"):
        if needle not in guard_run:
            errors.append(f"{name}:proof: target-lock step must pin {needle}")
    if "${{" in guard_run:
        errors.append(f"{name}:proof: target-lock step must read inputs via the environment only")
    if gradual.get("id") != "gradual":
        errors.append(f"{name}:proof: the central action step must carry id gradual")
    if gradual.get("uses") != GRADUAL_PROOF_ACTION:
        errors.append(f"{name}:proof: must call the pinned central gradual-promote action")
    if (gradual.get("with") or {}) != GRADUAL_PROOF_WITH:
        errors.append(f"{name}:proof: central action inputs must stay pinned with every error-rate input explicit")
    if upload.get("if") != "always()":
        errors.append(f"{name}:proof: upload must run with if: always() so refusals keep their evidence")
        return errors
    if not str(upload.get("uses", "")).startswith("actions/upload-artifact@") or upload.get("with") != {
            "name": "gradual-promote-proof-${{ github.run_id }}-${{ github.run_attempt }}",
            "path": "proof-evidence/",
            "if-no-files-found": "warn", "retention-days": "14"}:
        errors.append(f"{name}:proof: must upload the run evidence artifact for 14 days and warn if absent")
    text = str(job).lower().replace(" ", "")
    for marker in ("production", "tojson(secrets", "secrets[", "set-x", "setx", "xtrace",
                   "wrangler", "/health", "/readyz"):
        if marker in text:
            errors.append(f"{name}:proof: must not contain {marker!r}")
    # workers.dev appears only as the synthetic host shape in the guard's
    # domain case pattern (accept plus single-label rejection); anywhere else
    # it would be a deploy route.
    if text.count("workers.dev") != 2 \
            or "two-bot-next-gradual-proof.*.workers.dev" not in guard_run \
            or "two-bot-next-gradual-proof.*.*.workers.dev" not in guard_run:
        errors.append(f"{name}:proof: workers.dev may appear only in the guard domain pattern")
    secrets = set(re.findall(r"secrets\.([a-z0-9_]+)", text))
    if secrets != {"staging_cloudflare_api_token", "cloudflare_account_id"}:
        errors.append(f"{name}:proof: must read only the staging Cloudflare pair")
    return errors


def release_errors(workflow):
    """The release chain fails closed on an empty dispatch, never as a quiet green.

    release.yml is dispatch-only with the dry_run and release_tag inputs
    (per-promote sha tagging is retired), and every job but the verdict is
    input-guarded: an all-default dispatch skips sbom-target, release-sbom,
    verify-sbom and attach-sbom and would read green with nothing published.
    One verdict job runs after all four (no input guard, always() so failures
    still judge): it fails the run with an error naming the skipped jobs and
    why when every input sits at its default, fails a release_tag publication
    dispatched from any ref but main, fails on any failed or cancelled
    dependency, and passes otherwise, so the dry_run and release_tag
    dispatches behave exactly as before (their designed skips stay green).
    Every real job carries an explicit timeout: the SBOM plumbing
    (sbom-target, verify-sbom, attach-sbom) and the verdict 5 minutes.
    Publication is main-only and the write token stays in attach-sbom alone:
    sbom-target refuses a release_tag dispatch from another ref before any
    write token exists, verify-sbom runs the source-verification script with
    contents:read, and attach-sbom (contents:write, main-guarded) runs no
    checkout and no repository script, only the asset upload.
    """
    name = "release.yml"
    errors = []
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent")
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch"}:
        errors.append(f"{name}: must be dispatch-only (no push/pull_request/schedule)")
    else:
        dispatch = on.get("workflow_dispatch") or {}
        inputs = (dispatch.get("inputs") or {}) if isinstance(dispatch, dict) else {}
        if set(dispatch) != {"inputs"} or set(inputs) != {"dry_run", "release_tag"}:
            errors.append(f"{name}: workflow_dispatch must carry exactly dry_run and release_tag")
        else:
            dry_run = inputs.get("dry_run") or {}
            release_tag = inputs.get("release_tag") or {}
            if dry_run.get("type") != "boolean" or dry_run.get("default") not in (False, "false"):
                errors.append(f"{name}: dry_run must be an opt-in boolean defaulting to false")
            if release_tag.get("type") != "string" or release_tag.get("default") != "":
                errors.append(f"{name}: release_tag must be a string defaulting to empty")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"sbom-target", "release-sbom", "verify-sbom", "attach-sbom", "verdict"}:
        errors.append(f"{name}: jobs must be exactly sbom-target, release-sbom, verify-sbom, attach-sbom and verdict")
        return errors
    for job_id, expected_timeout in (("sbom-target", "5"), ("verify-sbom", "5"), ("attach-sbom", "5")):
        if jobs[job_id].get("timeout-minutes") != expected_timeout:
            errors.append(f"{name}:{job_id}: timeout must stay {expected_timeout} minutes")
    main_ref = "github.ref == 'refs/heads/main'"
    if main_ref not in str(jobs["sbom-target"].get("if") or ""):
        errors.append(f"{name}:sbom-target: release_tag publication must stay main-guarded")
    verify_sbom = jobs["verify-sbom"]
    if verify_sbom.get("needs") != ["sbom-target", "release-sbom"]:
        errors.append(f"{name}:verify-sbom: must run after sbom-target and release-sbom")
    if "needs.release-sbom.result == 'success'" not in str(verify_sbom.get("if") or ""):
        errors.append(f"{name}:verify-sbom: must only verify after a successful release-sbom")
    if verify_sbom.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:verify-sbom: script execution must keep contents:read only")
    if "release-sbom-target.py --verify-source" not in str(verify_sbom.get("steps") or ""):
        errors.append(f"{name}:verify-sbom: must run the source-verification script")
    attach = jobs["attach-sbom"]
    if attach.get("needs") != ["sbom-target", "verify-sbom"]:
        errors.append(f"{name}:attach-sbom: must run after sbom-target and verify-sbom")
    # The !cancelled() wrapper drops GitHub's implicit success() guard, so
    # the explicit success check is what keeps a failed/cancelled/skipped
    # verification from ever scheduling the upload.
    if "needs.verify-sbom.result == 'success'" not in str(attach.get("if") or ""):
        errors.append(f"{name}:attach-sbom: must only upload after a successful verify-sbom")
    if main_ref not in str(attach.get("if") or ""):
        errors.append(f"{name}:attach-sbom: the write job must stay main-guarded")
    attach_runs = "\n".join(str(step.get("run") or "") for step in attach.get("steps") or [])
    if "git/ref/tags/" not in attach_runs or 'test "$obj_sha" = "$EXPECTED_SHA"' not in attach_runs:
        errors.append(f"{name}:attach-sbom: must re-resolve the tag to the expected SHA before upload")
    if attach.get("permissions") != {"contents": "write"}:
        errors.append(f"{name}:attach-sbom: must keep contents:write only")
    for step in attach.get("steps") or []:
        if "actions/checkout" in str(step.get("uses") or ""):
            errors.append(f"{name}:attach-sbom: the write job must not check out a ref")
        if "scripts/" in str(step.get("run") or ""):
            errors.append(f"{name}:attach-sbom: the write job must not run a repository script")
    verdict = jobs["verdict"]
    if verdict.get("name") != "release verdict (fail closed on empty dispatch)":
        errors.append(f"{name}:verdict: consumer job identity changed")
    if verdict.get("needs") != ["sbom-target", "release-sbom", "verify-sbom", "attach-sbom"]:
        errors.append(f"{name}:verdict: must run after sbom-target, release-sbom, verify-sbom and attach-sbom")
    if verdict.get("if") != "${{ always() }}":
        errors.append(f"{name}:verdict: must run with if: always() so failures still judge")
    if verdict.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:verdict: must keep contents:read only")
    if verdict.get("runs-on") != expected_runner(name, "verdict"):
        errors.append(f"{name}:verdict: must use the pinned release runner")
    if verdict.get("timeout-minutes") != "5":
        errors.append(f"{name}:verdict: timeout must stay 5 minutes")
    for key in ("uses", "environment", "services", "container",
                "continue-on-error", "strategy", "env"):
        if key in verdict:
            errors.append(f"{name}:verdict: must not set {key} (it judges with inputs and results only)")
    if "secrets." in str(verdict):
        errors.append(f"{name}:verdict: must never read a secret")
    steps = verdict.get("steps", [])
    if len(steps) != 1 or any("if" in step or "continue-on-error" in step for step in steps):
        errors.append(f"{name}:verdict: must run exactly one unconditional verdict step")
        return errors
    step = steps[0]
    if step.get("env") != {"DRY_RUN": "${{ inputs.dry_run }}",
                           "RELEASE_TAG": "${{ inputs.release_tag }}",
                           "DISPATCH_REF": "${{ github.ref }}",
                           "SBOM_TARGET_RESULT": "${{ needs.sbom-target.result }}",
                           "RELEASE_SBOM_RESULT": "${{ needs.release-sbom.result }}",
                           "VERIFY_SBOM_RESULT": "${{ needs.verify-sbom.result }}",
                           "ATTACH_SBOM_RESULT": "${{ needs.attach-sbom.result }}"}:
        errors.append(f"{name}:verdict: step must bind exactly the dispatch inputs and job results "
                      "via the environment")
    run = str(step.get("run") or "")
    for needle in ("DRY_RUN", "RELEASE_TAG", "DISPATCH_REF", "refs/heads/main", "skipped",
                   "failure", "cancelled", "::error::"):
        if needle not in run:
            errors.append(f"{name}:verdict: missing pin {needle}")
    if run.count("sys.exit(1)") != 1:
        errors.append(f"{name}:verdict: must fail exactly once, on an empty dispatch or a failed dependency")
    if "uses" in step or "${{" in run:
        errors.append(f"{name}:verdict: step must use the environment only, never an inline expression")
    return errors


def daily_digest_errors(workflow):
    """daily-digest cuts at most one vYYYY.MDD.P tag a day and alerts when production moved but no tag was made.

    Schedule-only plus manual dispatch: one daily cron at an off-minute (never
    :00 or :30, never bunched with the deploy-production backstop) and a
    dry_run-only dispatch. The digest job resolves the live production SHA
    (/readyz, falling back to the newest recorded successful production
    Deployment: rows whose description is a deploy ID),
    plans and publishes through the shared CalVer action (both steps pinned to
    one full TogetherWeOwn/.github commit) around the daily-digest.cjs
    adapter, and dispatches the SBOM chain for the fresh or existing release. The alert job consumes owed-digest outputs even
    on a failed publication, or a digest job that failed before classification
    with a proven live SHA, and opens the `daily-digest` incident issue with
    the job token (issues: write), no environment or secret.
    """
    name = "daily-digest.yml"
    errors = []
    on = workflow.get("on") or {}
    if set(on) != {"schedule", "workflow_dispatch"}:
        errors.append(f"{name}: must run on a daily schedule or manual dispatch only")
    else:
        schedules = on.get("schedule") or []
        if len(schedules) != 1 or not isinstance(schedules[0], dict):
            errors.append(f"{name}: must carry exactly one daily schedule")
        else:
            cron = schedules[0].get("cron", "")
            parts = str(cron).split()
            if len(parts) != 5 or parts[1] == "*" or parts[2] != "*" or parts[3] != "*":
                errors.append(f"{name}: schedule must be daily, not {cron!r}")
            elif parts[0] in ("0", "30", "*/5", "*"):
                errors.append(f"{name}: schedule must use an off-minute, not {parts[0]!r}")
            if cron == "42 7 * * *":
                errors.append(f"{name}: schedule must not bunch with the deploy-production backstop")
        dispatch = on.get("workflow_dispatch") or {}
        inputs = (dispatch.get("inputs") or {}) if isinstance(dispatch, dict) else {}
        if set(dispatch) != {"inputs"} or set(inputs) != {"dry_run"}:
            errors.append(f"{name}: workflow_dispatch must carry exactly dry_run")
        elif inputs["dry_run"].get("type") != "boolean":
            errors.append(f"{name}: dry_run must be an opt-in boolean defaulting to false")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    if workflow.get("concurrency") != {"group": "daily-digest", "cancel-in-progress": "false"}:
        errors.append(f"{name}: must serialize digests at the top level without cancelling")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"digest", "alert"}:
        errors.append(f"{name}: jobs must be exactly digest and alert")
        return errors
    digest = jobs["digest"]
    if digest.get("if") != "github.ref == 'refs/heads/main'":
        errors.append(f"{name}:digest: must run on main only")
    if digest.get("permissions") != {"contents": "write", "deployments": "read", "actions": "write"}:
        errors.append(f"{name}:digest: must tag the release, read Deployments and dispatch SBOM only")
    if not runner_allowed("digest", digest.get("runs-on")):
        errors.append(f"{name}:digest: must use the explicit ubuntu-latest runner for job 'digest'")
    digest_text = str(digest)
    for required in ("PRODUCTION_WORKER_URL", "python3 scripts/digest_resolve.py",
                     "daily-digest.cjs", "gh workflow run release.yml --ref main -f release_tag="):
        if required not in digest_text:
            errors.append(f"{name}:digest: missing pin {required}")
    if "release-on-promote" in digest_text or "vX.Y.Z" in digest_text:
        errors.append(f"{name}:digest: must not reference the retired per-promote tagging")
    calver = [step.get("uses", "") for step in digest.get("steps") or []
              if "actions/calver" in str(step.get("uses", ""))]
    calver_pin = re.compile(r"TogetherWeOwn/\.github/actions/calver@[0-9a-f]{40}")
    if len(calver) != 2 or len(set(calver)) != 1 or not all(calver_pin.fullmatch(u) for u in calver):
        errors.append(f"{name}:digest: plan and publish must use the shared CalVer action "
                      "pinned to one full commit SHA")
    outputs = digest.get("outputs") or {}
    for output in ("released", "tag_name", "prod_changed", "live_sha", "prev_tag"):
        if output not in outputs:
            errors.append(f"{name}:digest: must publish the {output} output for the alert gate")
    alert = jobs["alert"]
    if alert.get("needs") != "digest":
        errors.append(f"{name}:alert: must wait for the digest job")
    expected_alert_if = ("${{ !cancelled() && inputs.dry_run != true && "
                         "((needs.digest.outputs.prod_changed == 'true' && "
                         "needs.digest.outputs.released != 'true') || "
                         "(needs.digest.result == 'failure' && "
                         "needs.digest.outputs.prod_changed == '' && "
                         "needs.digest.outputs.live_sha != '')) }}")
    if alert.get("if") != expected_alert_if:
        errors.append(f"{name}:alert: must consume owed-digest outputs even on failure, "
                      "never on a dry run")
    if alert.get("permissions") != {"contents": "read", "issues": "write"}:
        errors.append(f"{name}:alert: must keep contents:read plus issues:write only")
    if "environment" in alert:
        errors.append(f"{name}:alert: the incident issue sink needs no environment")
    if not runner_allowed("alert", alert.get("runs-on")):
        errors.append(f"{name}:alert: must use the explicit ubuntu-latest runner for job 'alert'")
    alert_text = str(alert)
    for required in ("${{ secrets.GITHUB_TOKEN }}", "scripts/digest_alert.py",
                     "needs.digest.outputs.live_sha", "needs.digest.outputs.prev_tag"):
        if required not in alert_text:
            errors.append(f"{name}:alert: missing pin {required}")
    return errors


PRODUCTION_GATE_IF = (
    "!cancelled() && needs.guard.result == 'success' "
    "&& (needs.guard.outputs.protected_release != 'true' || needs.release-apply.result == 'success') "
    "&& needs.guard.outputs.mode == 'deploy' && needs.guard.outputs.allow_unstaged != 'true' "
    "&& needs.guard.outputs.skip == ''"
)


def production_errors(workflow):
    """deploy-production is the one live route: dispatch, green-staging completion or schedule, chained to staging."""
    name = "deploy-production.yml"
    errors = []
    on = workflow.get("on") or {}
    if set(on) != {"workflow_dispatch", "workflow_run", "schedule"}:
        errors.append(f"{name}: production must run on dispatch, staging completion or schedule only")
    else:
        run_trigger = (on.get("workflow_run") or {})
        if (run_trigger.get("workflows") != ["deploy-staging"]
                or run_trigger.get("types") != ["completed"]
                or run_trigger.get("branches") != ["main"]):
            errors.append(f"{name}: workflow_run must be a completed deploy-staging run on main only")
        if not isinstance(on.get("schedule"), list) or not on.get("schedule"):
            errors.append(f"{name}: schedule must carry the daily backstop")
    jobs = workflow.get("jobs", {})
    production, guard = jobs.get("production", {}), jobs.get("guard", {})
    soak, recheck = jobs.get("soak", {}), jobs.get("recheck", {})
    if soak.get("uses") == "./.github/workflows/staging-soak.yml":
        soak = soak_view({**load_workflows(), name: workflow})
    needs = production.get("needs")
    needs = [needs] if isinstance(needs, str) else (needs or [])
    expected_production_if = (
        "!cancelled() && needs.guard.result == 'success' && needs.guard.outputs.mode != 'interrupted-recovery' "
        "&& needs.guard.outputs.skip == '' && "
        "(needs.guard.outputs.protected_release != 'true' || needs.release-apply.result == 'success') && "
        "(needs.soak.result == 'success' || needs.soak.result == 'skipped') && "
        "((needs.guard.outputs.auto != 'true' && needs.recheck.result == 'skipped') || "
        "(needs.recheck.result == 'success' && needs.recheck.outputs.skip == '')) && "
        "(needs.guard.outputs.mode == 'rollback' || needs.guard.outputs.allow_unstaged == 'true' || "
        "(needs.schema-gate.result == 'success' && needs.roles-gate.result == 'success' && "
        "needs.staging-soak-evidence.result == 'success' && needs.staging-soak-evidence.outputs.skip == '')) && "
        "(needs.guard.outputs.enable_statbot_capture != 'true' || needs.capture-index.result == 'success')"
    )
    if production.get("environment") != "production" \
            or set(needs) != {"guard", "soak", "recheck", "schema-gate", "roles-gate", "staging-soak-evidence",
                                "release-plan", "release-prepare", "release-apply", "capture-index"}:
        errors.append(f"{name}:production: must wait for the guard, the soak, the recheck, "
                      "the schema gate, the roles gate, the staging soak evidence and the protected Environment")
    if production.get("if") != expected_production_if:
        errors.append(f"{name}:production: rollback may bypass skipped gates; deploy requires both gates, "
                      "a completed soak, a fresh recheck and no skip; cancelled runs never deploy")
    recovery = jobs.get("release-reconcile", {})
    if (recovery.get("needs") != "guard" or recovery.get("if") != "needs.guard.outputs.mode == 'interrupted-recovery'"
            or recovery.get("with") != {"origin-run-id": "${{ inputs.release_recovery_run_id }}"}):
        errors.append(f"{name}: interrupted recovery must run only from the protected recovery guard")
    for job_id in PRODUCTION_RECOVERY_CALL_JOBS:
        if jobs.get(job_id, {}).get("secrets") != PRODUCTION_RECOVERY_SECRET_BINDINGS:
            errors.append(f"{name}:{job_id}: must pass only the four named recovery Environment secrets")
    # The production job shares its lane with the protected status read. The guard, gates,
    # soak and recheck run outside it, so a sleeping automatic promotion can
    # never delay an operator rollback.
    if workflow.get("concurrency") != {"group": PRODUCTION_RELEASE_GROUP,
                                       "cancel-in-progress": "false", "queue": "max"}:
        errors.append(f"{name}: only a fresh manual protected release may hold the workflow-wide production lane")
    if jobs.get("production", {}).get("concurrency") != {"group": PRODUCTION_GROUP,
                                                         "cancel-in-progress": "false", "queue": "max"}:
        errors.append(f"{name}:production: must hold the deploy-production lane without cancelling")
    for job_id in ("guard", "schema-gate", "roles-gate", "staging-soak-evidence", "recheck"):
        if "concurrency" in jobs.get(job_id, {}):
            errors.append(f"{name}:{job_id}: must not hold the deploy lane")
    expected_soak_if = ("needs.guard.outputs.skip == '' && needs.guard.outputs.mode == 'deploy' "
                        "&& needs.guard.outputs.allow_unstaged != 'true'")
    if soak.get("needs") != "guard" or soak.get("if") != expected_soak_if:
        errors.append(f"{name}:soak: every ordinary candidate needs the bounded live measurement job")
    if soak.get("concurrency") != {"group": "staging-lifecycle", "cancel-in-progress": "false", "queue": "max"}:
        errors.append(f"{name}:soak: must hold the canonical staging lock, never the production lane")
    if (soak.get("environment") != {"name": "staging", "deployment": "false"}
            or soak.get("permissions") != {"contents": "read", "actions": "read"}
            or soak.get("timeout-minutes") != "50"):
        errors.append(f"{name}:soak: must retain the staging-only read scope and 50-minute job cleanup budget")
    soak_steps = soak.get("steps") or []
    expected_names = [None, None, "Acquire and ready the guarded staging candidate",
        "Record the soak-baseline REST counters", "Measure a fresh live staging interval",
        "Read the candidate's staging journeys and soak REST counters",
        "Recheck the original grant after final sampling", "Release the original staging soak window",
        "Retain staging soak lifecycle and measurement evidence"]
    if [step.get("name") for step in soak_steps] != expected_names:
        errors.append(f"{name}:soak: must keep startup/baseline/measurement/sample/recheck/release/artifact order")
    else:
        # Match the reviewed begin checkout and independently pin its source and credential settings.
        expected_checkout = {
            **SOAK_BEGIN_CHECKOUT,
            "with": {**SOAK_BEGIN_CHECKOUT["with"], "ref": "${{ github.sha }}",
                     "persist-credentials": "false", "fetch-depth": "1"},
        }
        if soak_steps[0] != expected_checkout:
            errors.append(f"{name}:soak: tooling must come from the workflow head without persisted credentials")
        receipt = "${{ runner.temp }}/staging-soak-use.ndjson"
        control = {"STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}",
            "OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}",
            "STAGING_USE_RECEIPT": receipt}
        retained = {**control, "STAGING_USE_SHA": "${{ needs.guard.outputs.sha }}",
            "STAGING_USE_DEPLOYMENT": "${{ steps.staging-use-begin.outputs.deployment_id }}",
            "STAGING_USE_EXPIRES_AT": "${{ steps.staging-use-begin.outputs.expires_at }}"}
        for index, command, env in (
                (2, "node wrangler/scripts/staging-use-pipeline.mjs begin", {**control,
                    "STAGING_USE_EXPECTED_SHA": "${{ needs.guard.outputs.sha }}", "STAGING_USE_MINUTES": "40"}),
                (4, "node wrangler/scripts/staging-soak-window.mjs", {**retained, "FULL_SOAK":
                    "${{ needs.guard.outputs.auto == 'true' || (github.event_name == 'workflow_dispatch' && needs.guard.outputs.takeover == 'true' && needs.guard.outputs.allow_unstaged != 'true') }}"}),
                (6, "node wrangler/scripts/staging-use-pipeline.mjs consume", retained),
                (7, "node wrangler/scripts/staging-use-pipeline.mjs finish", {**control,
                    "STAGING_USE_EXPIRES_AT": "${{ steps.staging-use-begin.outputs.expires_at }}"})):
            step = soak_steps[index]
            if step.get("run") != command or step.get("env") != env or "continue-on-error" in step:
                errors.append(f"{name}:soak:{index}: must use only the original run-bound lifecycle authority")
            expected_if = "always() && steps.staging-use-begin.outputs.expires_at != '' && steps.admission.outcome == 'success'" if index == 7 else None
            if step.get("if") != expected_if:
                errors.append(f"{name}:soak:{index}: lifecycle readiness is mandatory and release always runs")
        if soak_steps[2].get("id") != "staging-use-begin" or soak_steps[5].get("id") != "judge":
            errors.append(f"{name}:soak: lifecycle and regression output producers must stay bound")
        for index in (3, 5):
            if "OWNERSHIP_CONTROL_TOKEN" in str(soak_steps[index]) or "if" in soak_steps[index] \
                    or "continue-on-error" in soak_steps[index]:
                errors.append(f"{name}:soak:{index}: measurement has no lifecycle secret and must run")
        sample = soak_steps[5].get("run", "")
        if '--baseline-counters "$RUNNER_TEMP/staging-soak-baseline.json"' not in sample:
            errors.append(f"{name}:soak: same-job baseline must always reach the regression gate")
        artifact = soak_steps[8]
        if (artifact.get("if") != "always()" or artifact.get("with") != {
                "name": "staging-soak-${{ github.run_id }}-${{ github.run_attempt }}",
                "path": "${{ runner.temp }}/staging-soak-use.ndjson\n${{ runner.temp }}/staging-soak-*.json\n",
                "if-no-files-found": "error", "retention-days": "7"}):
            errors.append(f"{name}:soak: always retain run/attempt lifecycle and measurement evidence")
    if soak.get("outputs") != {"skip": "${{ steps.judge.outputs.skip }}", "evidence": "${{ steps.judge.outputs.evidence }}"}:
        errors.append(f"{name}:soak: must publish the measured regression outputs")
    expected_recheck_if = (
        "!cancelled() && needs.guard.result == 'success' && needs.guard.outputs.skip == '' && "
        "needs.guard.outputs.mode == 'deploy' && needs.guard.outputs.auto == 'true' && "
        "(needs.soak.result == 'success' || needs.soak.result == 'skipped') && "
        "needs.schema-gate.result == 'success' && needs.roles-gate.result == 'success' && "
        "needs.staging-soak-evidence.result == 'success' && needs.staging-soak-evidence.outputs.skip == ''"
    )
    if recheck.get("needs") != ["guard", "soak", "schema-gate", "roles-gate", "staging-soak-evidence"]:
        errors.append(f"{name}:recheck: must wait for the guard, the soak and both gates "
                      "(the fresh read happens after the last long build)")
    if recheck.get("if") != expected_recheck_if:
        errors.append(f"{name}:recheck: must recheck only automatic deploys after the soak and both gates")
    # The live staging leg stays inside soak's lock; this job only forwards
    # its completed verdict. A skipped/failed cleanup cannot certify promotion.
    evidence_job = jobs.get("staging-soak-evidence", {})
    expected_evidence_if = ("!cancelled() && needs.guard.result == 'success' && needs.guard.outputs.skip == '' "
        "&& needs.guard.outputs.mode == 'deploy' && needs.guard.outputs.allow_unstaged != 'true' "
        "&& github.run_attempt == 1 && needs.soak.result == 'success'")
    if (evidence_job.get("needs") != ["guard", "soak"] or "environment" in evidence_job
            or evidence_job.get("permissions") != {"contents": "read"}
            or evidence_job.get("if") != expected_evidence_if):
        errors.append(f"{name}:staging-soak-evidence: only a successful bounded soak can publish evidence")
    evidence_steps = evidence_job.get("steps") or []
    if (len(evidence_steps) != 1 or evidence_steps[0].get("id") != "judge"
            or evidence_steps[0].get("env") != {"SKIP": "${{ needs.soak.outputs.skip }}",
                "EVIDENCE": "${{ needs.soak.outputs.evidence }}"}
            or "secrets." in str(evidence_job) or "PRODUCTION_" in str(evidence_job)):
        errors.append(f"{name}:staging-soak-evidence: verdict projection has no live credential or authority")
    else:
        publisher = evidence_steps[0].get("run", "")
        if any(pin not in publisher for pin in ('json.loads(evidence)', 'os.environ["GITHUB_OUTPUT"]',
                'skip={skip}', 'evidence={evidence}')):
            errors.append(f"{name}:staging-soak-evidence: validate and forward the measured verdict")
    if (evidence_job.get("outputs") or {}) != {"skip": "${{ steps.judge.outputs.skip }}",
                                               "evidence": "${{ steps.judge.outputs.evidence }}"}:
        errors.append(f"{name}:staging-soak-evidence: must publish the skip and evidence outputs")
    if (recheck.get("outputs") or {}).get("skip") != "${{ steps.recheck.outputs.skip }}":
        errors.append(f"{name}:recheck: must publish the skip output for production")
    recheck_text = str(recheck)
    for required in ("vars.PRODUCTION_AUTO_PROMOTE_HOLD_UNTIL", "vars.PRODUCTION_AUTO_PROMOTE_DISABLED", "needs.guard.outputs.sha",
                     'skip = "auto-promote-disabled"', 'skip = "live"', 'skip = "older-than-live"',
                     'skip = "operator-dispatch-active"',
                     'skip = "dispatch-check-unreadable"',
                     "compare/{target}...{live}",
                     "actions/workflows/deploy-production.yml/runs"):
        if required not in recheck_text:
            errors.append(f"{name}:recheck: missing check {required}")
    if (recheck.get("permissions") or {}).get("actions") != "read":
        errors.append(f"{name}:recheck: must read workflow runs to see an active operator dispatch")
    guard_outputs = guard.get("outputs") or {}
    for output in ("auto", "green_at", "protected_release"):
        if output not in guard_outputs:
            errors.append(f"{name}:guard: must publish the {output} output for the soak and recheck jobs")
    for gate_name in ("schema-gate", "roles-gate"):
        if jobs.get(gate_name, {}).get("if") != PRODUCTION_GATE_IF:
            errors.append(f"{name}:{gate_name}: must run only for ordinary non-skipped deploys")
    guard_text = str(guard).lower()
    guard_markers = tuple(marker for marker in DEPLOY_MARKERS if marker not in ("production_worker_url", "/readyz"))
    if ("environment" in guard or "uses" in guard or "curl " in guard_text
            or any(marker in guard_text for marker in guard_markers)):
        errors.append(f"{name}:guard: deployment/probe alternative outside the production job")
    guard_script = "\n".join(step.get("run", "") for step in guard.get("steps", []))
    for required in ('urllib.request.Request(',
                     'worker_url + "/readyz"',
                     '"User-Agent": "two-bot-next-production-rollout/1.0"',
                     'urllib.request.urlopen(request, timeout=10)',
                     'live_report.get("build_revision") != sha'):
        if required not in guard_script:
            errors.append(f"{name}:guard: missing live-SHA check {required}")
    if guard_script.count("urllib.request.urlopen(") != 1:
        errors.append(f"{name}:guard: unexpected live production probe")
    if guard_script.count("urllib.request.Request(") != 1:
        errors.append(f"{name}:guard: unexpected live production probe")
    # Lexical regression pins on the guard script. deploy-staging runs
    # execute (TOG-12856), so every production SHA needs a staging deploy
    # run on that SHA that concluded `success` (a `skipped` run does not
    # satisfy the guard).
    script = "\n".join(step.get("run", "") for step in guard.get("steps", []))
    guard_env = (guard.get("steps") or [{}])[0].get("env", {})
    # The dedicated non-expiring automatic-new-build disable: exactly
    # "true" skips automatic runs green; manual dispatch never reaches
    # the auto branch, so recovery is preserved.
    if guard_env.get("AUTO_DISABLED") != "${{ vars.PRODUCTION_AUTO_PROMOTE_DISABLED }}":
        errors.append(f"{name}:guard: must receive the dedicated auto-promote disable as an env")
    if 'skip = "auto-promote-disabled"' not in script:
        errors.append(f"{name}:guard: missing dedicated auto-promote disable skip")
    if 'os.environ.get("AUTO_DISABLED", "") == "true"' not in script:
        errors.append(f"{name}:guard: missing exact-true auto-promote disable check")
    for required in ("actions/workflows/deploy-staging.yml/runs", 'status="success"',
                     'refuse(f"deploy-staging has no successful run on {sha}")',
                     'rule.get("type") == "required_reviewers"',
                     'refuse("the production Environment has no required reviewers")'):
        if required not in script:
            errors.append(f"{name}:guard: missing check {required}")
    # Fault switches are absent from the entire production workflow, not
    # forwarded to a guard that promises to refuse them.
    # A deploy always takes over (10-20 13:31Z: a manual deploy without
    # takeover left production fenced); only the explicit cutover_hold
    # input keeps the fence held.
    inputs = ((on.get("workflow_dispatch") or {}).get("inputs") or {})
    takeover_input = inputs.get("takeover") or {}
    hold_input = inputs.get("cutover_hold") or {}
    if takeover_input.get("type") != "boolean" or takeover_input.get("default") not in (True, "true"):
        errors.append(f"{name}: takeover must be a boolean defaulting to true")
    if hold_input.get("type") != "boolean" or hold_input.get("default") not in (False, "false"):
        errors.append(f"{name}: cutover_hold must be an opt-in boolean defaulting to false")
    if guard_env.get("CUTOVER_HOLD") != "${{ inputs.cutover_hold }}":
        errors.append(f"{name}:guard: must receive cutover_hold as an input env")
    if 'takeover = "false" if cutover_hold == "true" else "true"' not in script:
        errors.append(f"{name}:guard: deploy mode must take over unless cutover_hold")
    # Recovery never waits for a human: a reviewer-less rollback runs only
    # on a verified production rollback snapshot of its exact target.
    for required in ('snapshot_run = verified_rollback_snapshot() if not reviewers and mode == "rollback" else None',
                     'collection(f"repos/{repo}/actions/artifacts"',
                     "target != (version, image, sha)",
                     'receipt.get("provenance_complete") is not True',
                     'PRODUCTION_WORKFLOW = ".github/workflows/deploy-production.yml"',
                     'origin.get("head_repository_id") != origin.get("repository_id")'):
        if required not in script:
            errors.append(f"{name}:guard: missing rollback snapshot check {required!r}")
    return errors


def production_deploy_id_errors(workflow, name="deploy-production.yml"):
    """The production deploy ID is derived in-lane, stamped, gated and recorded.

    The compute step derives `YYYY.MM.DD.N+sha7` from the guarded SHA inside
    the deploy-production lane (N counts today's recorded production deploy
    IDs, so a queued entry cannot mint a duplicate) before the render step stamps it;
    the readyz gate judges it; the record step stores the deploy as a GitHub
    Deployment with environment=production carrying the ID — never a tag or
    Release — with success only when the readyz gate passed and the
    error-rate gate did not fail. It runs after the auto-rollback so
    bookkeeping can never gate recovery. Rollbacks mint a fresh event ID
    and name themselves, since the restored build keeps its original
    stamped ID. No other step may call deploy_id.py.
    """
    errors = []
    jobs = workflow.get("jobs") or {}
    production = jobs.get("production") or {}
    steps = production.get("steps") or []

    def find(label, predicate):
        found = [step for step in steps if predicate(step)]
        if len(found) != 1:
            errors.append(f"{name}:production: must carry exactly one {label}")
            return None, -1
        return found[0], steps.index(found[0])

    compute, compute_at = find(
        "deploy-ID compute step",
        lambda step: step.get("name") == "Compute the deploy ID for this production deploy")
    if compute is not None:
        if (compute.get("env") or {}).get("GH_TOKEN") != "${{ github.token }}":
            errors.append(f"{name}:production: compute step must list Deployments with github.token")
        run = str(compute.get("run") or "")
        if ("tooling/scripts/deploy_id.py next --environment production --sha \"$SHA\"" not in run
                or '>> "$GITHUB_ENV"' not in run):
            errors.append(f"{name}:production: compute step must derive the production ID "
                          "from the guarded SHA")
    render, render_at = find(
        "deploy config render step",
        lambda step: step.get("name") == "Render the production deploy config with build identity")
    if render is not None and '--deploy-id "$DEPLOY_ID"' not in str(render.get("run") or ""):
        errors.append(f"{name}:production: render step must stamp the computed deploy ID")
    if compute_at >= 0 and render_at >= 0 and compute_at > render_at:
        errors.append(f"{name}:production: compute step must run before the render step stamps the ID")
    gate, _ = find(
        "readyz gate step",
        lambda step: step.get("name") == "Gate on stable /health + /readyz gateway-ready")
    if gate is not None:
        run = str(gate.get("run") or "")
        # The flag is conditional: real runs judge the computed ID only when
        # the deployed Dockerfile can stamp it, while a caller without an
        # exported ID (the stamping-transition suites run the gate without
        # one) or a pre-stamping guarded SHA judges the legacy shape.
        for required in ('deploy_id_arg=(--deploy-id "$DEPLOY_ID")',
                         '"${deploy_id_arg[@]}"'):
            if required not in run:
                errors.append(f"{name}:production: readyz gate must judge the computed "
                              "deploy ID when one is exported")
    error_gate, error_gate_at = find("promotion error-rate gate step",
                                     lambda step: step.get("id") == "error_rate_gate")
    record, record_at = find(
        "deployment record step",
        lambda step: step.get("name") == "Record the production deployment")
    if record is not None:
        condition = str(record.get("if") or "")
        if ("steps.deploy.outcome == 'success'" not in condition
                or "steps.rollback.outcome == 'success'" not in condition):
            errors.append(f"{name}:production: record step must run whenever a deploy "
                          "or rollback went out")
        env = record.get("env") or {}
        if env.get("GH_TOKEN") != "${{ github.token }}":
            errors.append(f"{name}:production: record step must create the Deployment with github.token")
        if env.get("GATE_OUTCOME") != "${{ steps.gate.outcome }}":
            errors.append(f"{name}:production: record step must judge the readyz gate outcome")
        if env.get("ERROR_GATE_OUTCOME") != "${{ steps.error_rate_gate.outcome }}":
            errors.append(f"{name}:production: record step must judge the error-rate gate outcome")
        run = str(record.get("run") or "")
        if ("tooling/scripts/deploy_id.py record --environment production --sha \"$SHA\"" not in run
                or '--deploy-id "$DEPLOY_ID"' not in run):
            errors.append(f"{name}:production: record step must record environment=production "
                          "for the guarded SHA")
        if '"$MODE" = "rollback"' not in run or "--rollback" not in run:
            errors.append(f"{name}:production: record step must name rollback records")
    if error_gate_at >= 0 and record_at >= 0 and record_at < error_gate_at:
        errors.append(f"{name}:production: record step must run after the error-rate gate judges")
    rollback_at = next((index for index, step in enumerate(steps)
                        if step.get("id") == "auto_rollback"), -1)
    if rollback_at >= 0 and record_at >= 0 and record_at < rollback_at:
        errors.append(f"{name}:production: record step must run after the auto-rollback "
                      "so bookkeeping can never gate recovery")
    if str(production).count("deploy_id.py") != 2:
        errors.append(f"{name}:production: only the compute and record steps may call deploy_id.py")
    return errors


def staging_active_errors(workflow):
    """The deploy job is live (TOG-12856): no static suspension guard.

    The job must carry no `if:` at all — unconditional on both the push/main
    and workflow_dispatch triggers — while keeping the `staging` environment
    scope, the public-hosted runner for job 'deploy', the fenced `release_fence`
    dispatch shape, default-deny top-level permissions and the least-privilege
    per-job grant. A job-level condition would silently skip deploys on some
    SHAs and leave the production guard refusing those SHAs; step-level
    guards are not an equivalent gate, so any job condition fails closed.
    """
    name = "deploy-staging.yml"
    errors = []
    job = (workflow.get("jobs") or {}).get("deploy", {})
    if "if" in job:
        errors.append(f"{name}:deploy: a job condition would silently skip staging deploys")
    if job.get("environment") != "staging":
        errors.append(f"{name}:deploy: must stay scoped to the staging environment")
    if not runner_allowed("deploy", job.get("runs-on")):
        errors.append(f"{name}:deploy: must use the explicit ubuntu-latest runner for job 'deploy'")
    gate_root = "${{ inputs.reviewed_plan != '' && '../tooling' || '..' }}"
    gate_commands = (
        "wrangler/scripts/ownership-control.mjs preflight",
        "scripts/worker_container_rollback.py snapshot",
        "scripts/staging_rollout.py receipt",
        "wrangler/scripts/ownership-control.mjs deployment-takeover",
        "scripts/staging_rollout.py verify",
        "wrangler/scripts/promotion-error-gate.mjs",
    )
    scripts = "\n".join(str(step.get("run") or "") for step in job.get("steps", []))
    if (job.get("env", {}).get("STAGING_GATE_ROOT") != gate_root
            or any(f'"${{STAGING_GATE_ROOT:-..}}"/{command}' not in scripts for command in gate_commands)):
        errors.append(f"{name}:deploy: reviewed-source deploy gates must use workflow-head tooling")
    for step in job.get("steps", []):
        if step.get("if") == STATIC_FALSE:
            errors.append(f"{name}:deploy: a statically-disabled step would report success without deploying")
            break
    return errors


# Pinned build image shared with the migration plan jobs (same runner
# binary, same toolchain). A digest bump must move all consumers together.
SCHEMA_GATE_IMAGE = ("rust:1.100-trixie@sha256:"
                     "e84068000361bf3d4a5ba2b7647f62893528b1eb9f847d7a23b493f5ce8ea254")


def schema_gate_errors(workflow, name="deploy-staging.yml"):
    """Pre-deploy schema-drift gate: read-only plan, fail closed, no new privilege.

    One job runs on every deploy-staging run (no `if:`, `needs: soak-hold` only)
    through the no-reviewer `staging-migrate-plan` environment, builds the
    reviewed `staging-migrate` binary and fails the run with a `schema drift`
    error when `pending_before` is non-empty. The deploy job must `needs` the
    gate, so drift can never deploy silently. Plan-only: no migrator binding,
    no `--apply`, no role/grant route, no wrangler, no secret indexing.
    """
    errors = []
    jobs = workflow.get("jobs") or {}
    gate = jobs.get("schema-gate", {})
    if gate.get("environment") != "staging-migrate-plan":
        errors.append(f"{name}:schema-gate: must read only the staging-migrate-plan Environment binding")
    if gate.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:schema-gate: must keep contents:read only")
    if "if" in gate:
        errors.append(f"{name}:schema-gate: a job condition would bypass the stage gate")
    if gate.get("needs") != "soak-hold":
        errors.append(f"{name}:schema-gate: must wait only for the soak hold (it is the wait after the hold)")
    if not runner_allowed("schema-gate", gate.get("runs-on")):
        errors.append(f"{name}:schema-gate: must use the explicit ubuntu-latest runner for job 'schema-gate'")
    if gate.get("timeout-minutes") != "30":
        errors.append(f"{name}:schema-gate: timeout must stay 30 minutes")
    if (gate.get("container") or {}).get("image") != SCHEMA_GATE_IMAGE:
        errors.append(f"{name}:schema-gate: must build on the pinned plan-job image")
    deploy = jobs.get("deploy", {})
    needs = deploy.get("needs")
    needs = [needs] if isinstance(needs, str) else (needs or [])
    if "schema-gate" not in needs:
        errors.append(f"{name}:deploy: must needs the schema-gate (drift must block the deploy)")
    steps = gate.get("steps") or []
    if len(steps) != 6:
        errors.append(f"{name}:schema-gate: must run exactly checkout, SHA check, build, gate, tooling checkout and recovery proof")
        return errors
    checkout, sha_check, build, run, tooling, proof = steps
    if tooling != {"uses": "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
                   "if": "${{ inputs.reviewed_plan != '' }}",
                   "with": {"ref": "${{ github.sha }}", "path": "tooling", "persist-credentials": "false",
                            "fetch-depth": "1", "sparse-checkout-cone-mode": "false",
                            "sparse-checkout": (
                                "/scripts/build_identity.py\n"
                                "/scripts/ci/staging_migrate_claim.py\n"
                                "/scripts/ci/staging_rollback_compatibility.py\n"
                                "/scripts/rollback_proof.py\n"
                                "/scripts/script_intake.py\n"
                                "/scripts/staging_bootstrap.py\n"
                                "/scripts/staging_recovery_status.py\n"
                                "/scripts/staging_rollout.py\n"
                                "/scripts/worker_container_rollback.py\n"
                            )}}:
        errors.append(f"{name}:schema-gate: reviewed plan proof must use the credentialless sparse workflow checkout")
    if proof != {"name": "Verify the recovery plan and both ledgers", "id": "recovery-plan",
                 "if": "${{ inputs.recovery_mode != 'standard' }}",
                 "env": {"RECOVERY_PLAN_SOURCE": "${{ inputs.sha }}", "REVIEWED_PLAN": "${{ inputs.reviewed_plan }}",
                         "PLAN_TOOLING": "${{ inputs.reviewed_plan && 'tooling' || '.' }}"},
                 "run": 'python3 "$PLAN_TOOLING/scripts/staging_bootstrap.py" plan'}:
        errors.append(f"{name}:schema-gate: recovery proof must read only the successful gate's local plan")
    if not str(checkout.get("uses", "")).startswith("actions/checkout@") \
            or (checkout.get("with") or {}).get("persist-credentials") != "false" \
            or (checkout.get("with") or {}).get("fetch-depth") != "0":
        errors.append(f"{name}:schema-gate: checkout must be pinned, credentialless and full-depth")
    if ((sha_check.get("env") or {}).get("SOURCE_SHA") != DEPLOY_SHA_EXPRESSION
            or "git rev-parse HEAD" not in str(sha_check.get("run", ""))):
        errors.append(f"{name}:schema-gate: SHA check must pin the step to the dispatch-or-head SHA")
    if "cargo build -p two-bot-cutover --bin staging-migrate --locked" not in str(build.get("run", "")):
        errors.append(f"{name}:schema-gate: build must compile the reviewed staging-migrate binary locked")
    if (run.get("shell") != "bash" or "set -o pipefail" not in str(run.get("run", ""))
            or "scripts/ci/staging_schema_gate.py" not in str(run.get("run", ""))
            or "--source-sha" not in str(run.get("run", ""))
            or "TWO_BOT_STAGING_PLAN_DATABASE_URL" not in str(run.get("env", ""))
            or (run.get("env") or {}).get("SOURCE_SHA") != DEPLOY_SHA_EXPRESSION):
        errors.append(f"{name}:schema-gate: gate step must run the reviewed script over pipefail "
                      "with the plan binding and the dispatch-or-head SHA")
    # The expected staging identity is pinned independently of the secret
    # binding (vars, never derived from the URL): a wrong-target binding must
    # refuse instead of reading the wrong database.
    env_text = str(run.get("env", ""))
    for pin, var in (("TWO_BOT_STAGING_HOST", "vars.TWO_BOT_STAGING_HOST"),
                     ("TWO_BOT_STAGING_DATABASE", "vars.TWO_BOT_STAGING_DATABASE"),
                     ("TWO_BOT_STAGING_BRANCH_ID", "vars.TWO_BOT_STAGING_BRANCH_ID")):
        if pin not in env_text or var not in env_text:
            errors.append(f"{name}:schema-gate: gate step must pin {pin} from {var}")
    text = str(gate).lower().replace(" ", "")
    for marker in ("wrangler", "--apply", "migrator", "roles", "tojson(secrets", "secrets["):
        if marker in text:
            errors.append(f"{name}:schema-gate: must not contain {marker!r} (plan-only, no apply/grant route)")
    return errors


def production_schema_gate_errors(workflow, name="deploy-production.yml"):
    """Pre-deploy production schema-drift gate: read-only plan, fail closed.

    Ordinary deploys run one post-guard job (it needs the guarded SHA: a
    dispatch SHA is an input, not github.sha) through the no-reviewer
    `production-migrate-plan` environment. The job builds the reviewed
    `staging-migrate` binary and fails with `schema drift` when the guarded
    source is ahead of the production ledger. Rollback and live-SHA takeover
    modes explicitly skip it; the production job accepts those guard-validated
    waivers but otherwise requires this gate to succeed. Plan-only: no
    migrator binding, no `--apply`, no role/grant route, no wrangler, no
    secret indexing.
    """
    errors = []
    jobs = workflow.get("jobs") or {}
    gate = jobs.get("schema-gate", {})
    if gate.get("environment") != "production-migrate-plan":
        errors.append(f"{name}:schema-gate: must read only the production-migrate-plan Environment binding")
    if gate.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:schema-gate: must keep contents:read only")
    if gate.get("if") != PRODUCTION_GATE_IF:
        errors.append(f"{name}:gate: must run only for admitted deploys, after any protected apply")
    if gate.get("needs") != ["guard", "release-apply"]:
        errors.append(f"{name}:schema-gate: must wait for the guard (it gates the guarded SHA)")
    if not runner_allowed("schema-gate", gate.get("runs-on")):
        errors.append(f"{name}:schema-gate: must use the explicit ubuntu-latest runner for job 'schema-gate'")
    if gate.get("timeout-minutes") != "30":
        errors.append(f"{name}:schema-gate: timeout must stay 30 minutes")
    # Container env/options would reach every step, so the container is pinned whole.
    if gate.get("container") != {"image": SCHEMA_GATE_IMAGE}:
        errors.append(f"{name}:schema-gate: must build on the pinned plan-job image with no container env or options")
    production = jobs.get("production", {})
    needs = production.get("needs")
    needs = [needs] if isinstance(needs, str) else (needs or [])
    if "schema-gate" not in needs or "guard" not in needs:
        errors.append(f"{name}:production: must needs the guard and the schema-gate (drift must block the deploy)")
    steps = gate.get("steps") or []
    if len(steps) != 5:
        errors.append(f"{name}:schema-gate: must run exactly checkout, tooling checkout, SHA check, build and the gate")
        return errors
    checkout, tooling, sha_check, build, run = steps
    # Every step is pinned whole: no step may append to $GITHUB_ENV or
    # $GITHUB_PATH, add env, or overwrite the trusted tooling copy before the
    # gate reads the plan secret.
    if checkout != {
        "uses": "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
        "with": {
            "ref": "${{ needs.guard.outputs.sha }}",
            "persist-credentials": "false",
            "fetch-depth": "0",
        },
    }:
        errors.append(f"{name}:schema-gate: checkout must be pinned, credentialless, full-depth and on the guarded SHA")
    if tooling != {
        "uses": "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
        "with": {
            "ref": "${{ github.sha }}",
            "path": "tooling",
            "persist-credentials": "false",
            "fetch-depth": "1",
            "sparse-checkout": "/scripts/ci/production_schema_gate.py\n"
                               "/scripts/ci/schema_gate_common.py\n"
                               "/scripts/script_intake.py\n",
            "sparse-checkout-cone-mode": "false",
        },
    }:
        errors.append(f"{name}:schema-gate: tooling checkout must use only the reviewed schema gate files")
    if ({key: value for key, value in sha_check.items() if key != "run"} != {
            "name": "Deploy SHA must be exact",
            "env": {"SOURCE_SHA": "${{ needs.guard.outputs.sha }}"},
        }
            or shell_logical_lines(str(sha_check.get("run", ""))) != [
                'git config --global --add safe.directory "$GITHUB_WORKSPACE"',
                'test "$(git rev-parse HEAD)" = "$SOURCE_SHA"',
            ]):
        errors.append(f"{name}:schema-gate: SHA check must pin the step to the guarded SHA")
    if build != {"name": "Build runner",
                 "run": "cargo build -p two-bot-cutover --bin staging-migrate --locked"}:
        errors.append(f"{name}:schema-gate: build must compile the reviewed staging-migrate binary locked")
    # The gate step is pinned whole: only the trusted tooling copy runs, over
    # pipefail, with exactly the plan binding, identity pins and guard outputs.
    # No other env key (PYTHONPATH, BASH_ENV, PATH, LD_PRELOAD), working
    # directory, `if` or `continue-on-error` can slip in beside the secret,
    # and no job- or workflow-level env/defaults can reach the step.
    if (gate.keys() - {"name", "needs", "if", "runs-on", "timeout-minutes", "environment",
                       "permissions", "container", "steps"}
            or workflow.keys() & {"env", "defaults"}):
        errors.append(f"{name}:schema-gate: job and workflow must not set env, defaults, continue-on-error "
                      "or any other job key")
    if ({key: value for key, value in run.items() if key != "run"} != {
            "name": "Fail closed on schema drift",
            "env": {
                "TWO_BOT_PRODUCTION_PLAN_DATABASE_URL": "${{ secrets.TWO_BOT_PRODUCTION_PLAN_DATABASE_URL }}",
                "TWO_BOT_PRODUCTION_HOST": "${{ vars.TWO_BOT_PRODUCTION_HOST }}",
                "TWO_BOT_PRODUCTION_DATABASE": "${{ vars.TWO_BOT_PRODUCTION_DATABASE }}",
                "TWO_BOT_PRODUCTION_BRANCH_ID": "${{ vars.TWO_BOT_PRODUCTION_BRANCH_ID }}",
                "SOURCE_SHA": "${{ needs.guard.outputs.sha }}",
                "MODE": "${{ needs.guard.outputs.mode }}",
                "ALLOW_UNSTAGED": "${{ needs.guard.outputs.allow_unstaged }}",
            },
            "shell": "bash",
        }
            or shell_logical_lines(str(run.get("run", ""))) != [
                "set -o pipefail",
                'python3 tooling/scripts/ci/production_schema_gate.py'
                ' --binary ./target/debug/staging-migrate --source-sha "$SOURCE_SHA"'
                ' --mode "$MODE" --allow-unstaged "$ALLOW_UNSTAGED"',
            ]):
        errors.append(f"{name}:schema-gate: gate step must run the reviewed script over pipefail "
                      "with the plan binding, the guarded SHA and the guard-verified waive flags")
    # The expected production identity is pinned independently of the secret
    # binding (vars, never derived from the URL): a wrong-target binding must
    # refuse instead of reading the wrong database. A PlanetScale host also
    # takes the branch pin, exactly as production-migrate does.
    env_text = str(run.get("env", ""))
    for pin, var in (("TWO_BOT_PRODUCTION_HOST", "vars.TWO_BOT_PRODUCTION_HOST"),
                     ("TWO_BOT_PRODUCTION_DATABASE", "vars.TWO_BOT_PRODUCTION_DATABASE"),
                     ("TWO_BOT_PRODUCTION_BRANCH_ID", "vars.TWO_BOT_PRODUCTION_BRANCH_ID")):
        if pin not in env_text or var not in env_text:
            errors.append(f"{name}:schema-gate: gate step must pin {pin} from {var}")
    if "inputs." in str(gate):
        errors.append(f"{name}:schema-gate: must read only guard-verified outputs, never raw inputs")
    text = str(gate).lower().replace(" ", "")
    for marker in ("wrangler", "--apply", "migrator", "roles", "tojson(secrets", "secrets["):
        if marker in text:
            errors.append(f"{name}:schema-gate: must not contain {marker!r} (plan-only, no apply/grant route)")
    return errors


# Markers banned from the roles-gate job text (lowercased, spaces removed).
# `roles` itself is legitimate here (`db roles verify`); instead the ban
# targets the write binding (`migrator_database_url`), the plan-print
# subcommand (`rolesplan`: verify-only, never `db roles plan`), apply and
# wrangler routes, and secret indexing.
ROLES_GATE_MARKERS = ("wrangler", "--apply", "rolesplan", "migrator_database_url",
                      "tojson(secrets", "secrets[")


def roles_gate_errors(workflow, name="deploy-staging.yml"):
    """Pre-deploy role-drift gate: read-only verify, fail closed, no new privilege.

    One job runs on every deploy-staging run (no `if:`, `needs: soak-hold` only)
    through the no-reviewer `staging-migrate-plan` environment, builds the
    reviewed `two-bot` binary and fails the run when `db roles verify` reports
    any finding. The deploy job must `needs` the gate, so drift can never
    deploy silently. Verify-only: no migrator write binding, no `--apply`, no
    `roles plan` subcommand, no wrangler, no secret indexing.
    """
    errors = []
    jobs = workflow.get("jobs") or {}
    gate = jobs.get("roles-gate", {})
    if gate.get("environment") != "staging-migrate-plan":
        errors.append(f"{name}:roles-gate: must read only the staging-migrate-plan Environment binding")
    if gate.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:roles-gate: must keep contents:read only")
    if "if" in gate:
        errors.append(f"{name}:roles-gate: a job condition would let drift deploy silently")
    if gate.get("needs") != "soak-hold":
        errors.append(f"{name}:roles-gate: must wait only for the soak hold (it is the wait after the hold)")
    if not runner_allowed("roles-gate", gate.get("runs-on")):
        errors.append(f"{name}:roles-gate: must use the explicit ubuntu-latest runner for job 'roles-gate'")
    if gate.get("timeout-minutes") != "30":
        errors.append(f"{name}:roles-gate: timeout must stay 30 minutes")
    if (gate.get("container") or {}).get("image") != SCHEMA_GATE_IMAGE:
        errors.append(f"{name}:roles-gate: must build on the pinned plan-job image")
    deploy = jobs.get("deploy", {})
    needs = deploy.get("needs")
    needs = [needs] if isinstance(needs, str) else (needs or [])
    if "roles-gate" not in needs:
        errors.append(f"{name}:deploy: must needs the roles-gate (drift must block the deploy)")
    steps = gate.get("steps") or []
    if "continue-on-error" in gate:
        errors.append(f"{name}:roles-gate: job must not tolerate failure")
    if any("if" in step or "continue-on-error" in step for step in steps):
        errors.append(f"{name}:roles-gate: gate steps must not skip or tolerate failure")
    if len(steps) != 4:
        errors.append(f"{name}:roles-gate: must run exactly checkout, SHA check, build and the gate")
        return errors
    checkout, sha_check, build, run = steps
    if not str(checkout.get("uses", "")).startswith("actions/checkout@") \
            or (checkout.get("with") or {}).get("persist-credentials") != "false" \
            or (checkout.get("with") or {}).get("fetch-depth") != "0":
        errors.append(f"{name}:roles-gate: checkout must be pinned, credentialless and full-depth")
    if ((sha_check.get("env") or {}).get("SOURCE_SHA") != DEPLOY_SHA_EXPRESSION
            or "git rev-parse HEAD" not in str(sha_check.get("run", ""))):
        errors.append(f"{name}:roles-gate: SHA check must pin the step to the dispatch-or-head SHA")
    if "cargo build -p two-bot --bin two-bot --locked" not in str(build.get("run", "")):
        errors.append(f"{name}:roles-gate: build must compile the reviewed two-bot binary locked")
    expected_run = """set -o pipefail
python3 scripts/ci/roles_gate.py \\
  --binary ./target/debug/two-bot --target staging \\
  --expected-host "$TWO_BOT_STAGING_HOST" --expected-database "$TWO_BOT_STAGING_DATABASE" \\
  --expected-branch-id "$TWO_BOT_STAGING_BRANCH_ID"
"""
    if (run.get("shell") != "bash" or str(run.get("run", "")).strip() != expected_run.strip()
            or (run.get("env") or {}).get("TWO_DATABASE_URL")
            != "${{ secrets.TWO_BOT_STAGING_PLAN_DATABASE_URL }}"):
        errors.append(f"{name}:roles-gate: gate step must pin the exact fail-closed staging command and plan binding")
    # The expected staging identity is pinned independently of the secret
    # binding (vars, never derived from the URL): a wrong-target binding must
    # refuse instead of reading the wrong database.
    env_text = str(run.get("env", ""))
    for pin, var in (("TWO_BOT_STAGING_HOST", "vars.TWO_BOT_STAGING_HOST"),
                     ("TWO_BOT_STAGING_DATABASE", "vars.TWO_BOT_STAGING_DATABASE"),
                     ("TWO_BOT_STAGING_BRANCH_ID", "vars.TWO_BOT_STAGING_BRANCH_ID")):
        if pin not in env_text or var not in env_text:
            errors.append(f"{name}:roles-gate: gate step must pin {pin} from {var}")
    text = str(gate).lower().replace(" ", "")
    for marker in ROLES_GATE_MARKERS:
        if marker in text:
            errors.append(f"{name}:roles-gate: must not contain {marker!r} (verify-only, no apply/grant route)")
    return errors


def production_roles_gate_errors(workflow, name="deploy-production.yml"):
    """Pre-deploy production role-drift gate: read-only verify, fail closed.

    Ordinary deploys run one post-guard job (it needs the guarded SHA: a
    dispatch SHA is an input, not github.sha) through the no-reviewer
    `production-migrate-plan` environment. It builds the reviewed `two-bot`
    binary and fails when `db roles verify` reports any finding. Rollback and
    live-SHA takeover modes explicitly skip it; the production job accepts
    those guard-validated waivers but otherwise requires this gate to succeed.
    Verify-only: no migrator write binding, no `--apply`, no `roles plan`
    subcommand, no wrangler, no secret indexing.
    """
    errors = []
    jobs = workflow.get("jobs") or {}
    gate = jobs.get("roles-gate", {})
    if gate.get("environment") != "production-migrate-plan":
        errors.append(f"{name}:roles-gate: must read only the production-migrate-plan Environment binding")
    if gate.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:roles-gate: must keep contents:read only")
    if gate.get("if") != PRODUCTION_GATE_IF:
        errors.append(f"{name}:roles-gate: must run only for admitted deploys, after any protected apply")
    if gate.get("needs") != ["guard", "release-apply"]:
        errors.append(f"{name}:roles-gate: must wait for the guard and any protected apply")
    if not runner_allowed("roles-gate", gate.get("runs-on")):
        errors.append(f"{name}:roles-gate: must use the explicit ubuntu-latest runner for job 'roles-gate'")
    if gate.get("timeout-minutes") != "30":
        errors.append(f"{name}:roles-gate: timeout must stay 30 minutes")
    if (gate.get("container") or {}).get("image") != SCHEMA_GATE_IMAGE:
        errors.append(f"{name}:roles-gate: must build on the pinned plan-job image")
    production = jobs.get("production", {})
    needs = production.get("needs")
    needs = [needs] if isinstance(needs, str) else (needs or [])
    if "roles-gate" not in needs or "guard" not in needs:
        errors.append(f"{name}:production: must needs the guard and the roles-gate (drift must block the deploy)")
    steps = gate.get("steps") or []
    if "continue-on-error" in gate:
        errors.append(f"{name}:roles-gate: job must not tolerate failure")
    if any("if" in step or "continue-on-error" in step for step in steps):
        errors.append(f"{name}:roles-gate: gate steps must not skip or tolerate failure")
    if len(steps) != 5:
        errors.append(f"{name}:roles-gate: must run exactly checkout, tooling checkout, SHA check, build and the gate")
        return errors
    checkout, tooling, sha_check, build, run = steps
    if not str(checkout.get("uses", "")).startswith("actions/checkout@") \
            or (checkout.get("with") or {}).get("persist-credentials") != "false" \
            or (checkout.get("with") or {}).get("fetch-depth") != "0" \
            or "needs.guard.outputs.sha" not in str((checkout.get("with") or {}).get("ref", "")):
        errors.append(f"{name}:roles-gate: checkout must be pinned, credentialless, full-depth and on the guarded SHA")
    expected_tooling = {
        "ref": "${{ github.sha }}",
        "path": "tooling",
        "persist-credentials": "false",
        "fetch-depth": "1",
        "sparse-checkout": (
            "/scripts/ci/roles_gate.py\n"
            "/scripts/ci/production_schema_gate.py\n"
            "/scripts/ci/staging_schema_gate.py\n"
            "/scripts/ci/schema_gate_common.py\n"
            "/scripts/script_intake.py\n"
        ),
        "sparse-checkout-cone-mode": "false",
    }
    if not str(tooling.get("uses", "")).startswith("actions/checkout@") or tooling.get("with") != expected_tooling:
        errors.append(f"{name}:roles-gate: tooling checkout must use only the reviewed paths at the workflow commit")
    if ("needs.guard.outputs.sha" not in str(sha_check.get("env", ""))
            or "git rev-parse HEAD" not in str(sha_check.get("run", ""))):
        errors.append(f"{name}:roles-gate: SHA check must pin the step to the guarded SHA")
    if "cargo build -p two-bot --bin two-bot --locked" not in str(build.get("run", "")):
        errors.append(f"{name}:roles-gate: build must compile the reviewed two-bot binary locked")
    expected_run = """set -o pipefail
python3 tooling/scripts/ci/roles_gate.py \\
  --binary ./target/debug/two-bot --target production \\
  --expected-host "$TWO_BOT_PRODUCTION_HOST" --expected-database "$TWO_BOT_PRODUCTION_DATABASE" \\
  --expected-branch-id "$TWO_BOT_PRODUCTION_BRANCH_ID" \\
  --mode "$MODE" --allow-unstaged "$ALLOW_UNSTAGED"
"""
    run_env = run.get("env") or {}
    if (run.get("shell") != "bash" or str(run.get("run", "")).strip() != expected_run.strip()
            or run_env.get("TWO_DATABASE_URL")
            != "${{ secrets.TWO_BOT_PRODUCTION_PLAN_DATABASE_URL }}"
            or run_env.get("MODE") != "${{ needs.guard.outputs.mode }}"
            or run_env.get("ALLOW_UNSTAGED") != "${{ needs.guard.outputs.allow_unstaged }}"):
        errors.append(f"{name}:roles-gate: gate step must pin the exact production command and guard-verified values")
    # The expected production identity is pinned independently of the secret
    # binding (vars, never derived from the URL): a wrong-target binding must
    # refuse instead of reading the wrong database. A PlanetScale host also
    # takes the branch pin, exactly as production-migrate does.
    env_text = str(run.get("env", ""))
    for pin, var in (("TWO_BOT_PRODUCTION_HOST", "vars.TWO_BOT_PRODUCTION_HOST"),
                     ("TWO_BOT_PRODUCTION_DATABASE", "vars.TWO_BOT_PRODUCTION_DATABASE"),
                     ("TWO_BOT_PRODUCTION_BRANCH_ID", "vars.TWO_BOT_PRODUCTION_BRANCH_ID")):
        if pin not in env_text or var not in env_text:
            errors.append(f"{name}:roles-gate: gate step must pin {pin} from {var}")
    if "inputs." in str(gate):
        errors.append(f"{name}:roles-gate: must read only guard-verified outputs, never raw inputs")
    text = str(gate).lower().replace(" ", "")
    for marker in ROLES_GATE_MARKERS:
        if marker in text:
            errors.append(f"{name}:roles-gate: must not contain {marker!r} (verify-only, no apply/grant route)")
    return errors


def staging_callee_window_errors(name, workflow, consumer):
    """Pin the independent full-window shape of a reusable staging consumer.

    The callee takes exactly three required string inputs (the caller's grant),
    the optional test token and required Environment-resolved control token,
    and a group that is disjoint when called and the
    canonical lifecycle group when standalone. Three jobs only: `staging-window`
    (the only holder of the staging control credential before consumption;
    asserts the inherited grant, or begins a bounded standalone one), the
    original `consumer` (needs it, holds no control credential) and
    `staging-use-release` (standalone finish; never touches a caller's grant).
    """
    errors = []
    on = workflow.get("on") or {}
    call = on.get("workflow_call") or {}
    fields = {"secrets", "inputs", "outputs"} if name == "voice-synthetic.yml" else {"secrets", "inputs"}
    if on.get("workflow_dispatch") or set(call) != fields:
        errors.append(f"{name}: workflow_call takes exactly the two token secrets and the three grant inputs; "
                      "workflow_dispatch takes no inputs")
    if call.get("secrets") != {
            "TWO_VOICE_SYNTHETIC_BOT_TOKEN": {"required": "false"},
            "STAGING_OWNERSHIP_CONTROL_TOKEN": {"required": "true"}}:
        errors.append(f"{name}: workflow_call must declare only the optional test and required staging-control tokens")
    prepared = name in ("help-embed-synthetic.yml", "voice-synthetic.yml")
    inputs = call.get("inputs")
    expected_inputs = {key: {"type": "string", "required": "true"} for key in STAGING_USE_INPUTS}
    if prepared:
        expected_inputs["deploy_staging_call"] = {"type": "boolean", "required": "false", "default": "false"}
    if name == "voice-synthetic.yml":
        expected_inputs["artifact_invocation"] = {"type": "string", "required": "false", "default": ""}
    if inputs != expected_inputs:
        errors.append(f"{name}: workflow_call inputs must match the exact grant and call-mode profile")
    if workflow.get("concurrency") != {"group": STAGING_CALLEE_GROUPS[name], "cancel-in-progress": "false", "queue": "max"}:
        errors.append(f"{name}: group must be disjoint when called and staging-lifecycle standalone, "
                      "never cancelling")
    jobs = workflow.get("jobs") or {}
    expected_jobs = {"staging-window", consumer, "staging-use-release"}
    if prepared:
        expected_jobs.add("rerun-refusal")
    if set(jobs) != expected_jobs:
        errors.append(f"{name}: jobs must be exactly {sorted(expected_jobs)}")
    if prepared:
        refusal = {"needs": ["staging-window", consumer, "staging-use-release"],
                   "if": "always() && inputs.deploy_staging_call && (github.run_attempt > 1 || "
                         "inputs.staging_use_expires_at == '' || inputs.staging_use_sha == '' || "
                         "inputs.staging_use_deployment == '')",
                   "permissions": {}, "runs-on": "ubuntu-latest",
                   "timeout-minutes": "5" if name == "help-embed-synthetic.yml" else "1",
                   "steps": [{"run": "exit 1"}]}
        if jobs.get("rerun-refusal") != refusal:
            errors.append(f"{name}:rerun-refusal: must be the secret-free terminal failure sentinel")
    if not {"staging-window", consumer, "staging-use-release"} <= set(jobs):
        return errors
    for job_id, job in jobs.items():
        for key in ("concurrency", "continue-on-error", "uses", "services", "container", "strategy", "env"):
            if key in job:
                errors.append(f"{name}:{job_id}: must not set {key}")
    window = jobs["staging-window"]
    if set(window) - {"name"} != {"if", "permissions", "environment", "runs-on", "timeout-minutes",
                                  "outputs", "steps"}:
        errors.append(f"{name}:staging-window: unexpected job keys")
    window_if = "github.ref == 'refs/heads/main'"
    if prepared:
        window_if += (" && (!inputs.deploy_staging_call || (github.run_attempt == 1 && "
                      "inputs.staging_use_expires_at != '' && inputs.staging_use_sha != '' && "
                      "inputs.staging_use_deployment != ''))")
    if window.get("if") != window_if:
        errors.append(f"{name}:staging-window: must run only from main with the required attempt guard")
    if window.get("environment") != "staging":
        errors.append(f"{name}:staging-window: must read the staging Environment")
    if window.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:staging-window: must keep contents:read only")
    if window.get("timeout-minutes") != "8":
        errors.append(f"{name}:staging-window: timeout must stay 8 minutes")
    if not runner_allowed("staging-window", window.get("runs-on")):
        errors.append(f"{name}:staging-window: must use the explicit ubuntu-latest runner for job 'staging-window'")
    steps = window.get("steps") or []
    output_name = None
    kind = "voice" if consumer == "synthetic" else "help"
    if len(steps) != 5:
        errors.append(f"{name}:staging-window: must be checkout, setup-node, standalone begin, "
                      "inherited ready, always receipt upload")
    else:
        checkout, node, first, second, upload = steps
        # The begin/ready guards are disjoint, so either order is equivalent.
        ready, begin = (first, second) if str(first.get("run", "")).endswith(" ready") else (second, first)
        expected_upload = staging_receipt_upload(kind, "start", STAGING_USE_RECEIPT)
        if name == "voice-synthetic.yml":
            expected_upload["with"]["name"] += "${{ inputs.artifact_invocation != '' && format('-{0}', inputs.artifact_invocation) || '' }}"
        if {key: value for key, value in upload.items() if key != "name"} != expected_upload:
            errors.append(f"{name}:staging-window: must always upload the start receipt for 14 days, "
                          "failing on a missing file")
        checkout_inputs = {"persist-credentials": "false", "fetch-depth": "1"}
        if name == "voice-synthetic.yml":
            checkout_inputs.update({
                "sparse-checkout": "/wrangler/scripts/staging-use-pipeline.mjs\n"
                                   "/wrangler/scripts/staging-use.mjs\n"
                                   "/wrangler/scripts/is-direct-invocation.mjs\n"
                                   "/wrangler/scripts/ownership-control-response.mjs\n",
                "sparse-checkout-cone-mode": "false",
            })
        if checkout != {"uses": STAGING_CHECKOUT_USES, "with": checkout_inputs}:
            errors.append(f"{name}:staging-window: checkout must match the pinned action and exact inputs")
        if node != {"uses": STAGING_SETUP_NODE_USES,
                    "with": {"node-version": "22", "package-manager-cache": "false"}}:
            errors.append(f"{name}:staging-window: second step must be the pinned setup-node on Node 22")
        if set(ready) - {"name"} != {"if", "env", "run"} or ready.get("if") != "(inputs.deploy_staging_call || inputs.staging_use_expires_at != '')" \
                or ready.get("run") != "node wrangler/scripts/staging-use.mjs ready" or ready.get("env") != {
                    **STAGING_CONTROL_ENV,
                    "STAGING_USE_SHA": "${{ inputs.staging_use_sha }}",
                    "STAGING_USE_DEPLOYMENT": "${{ inputs.staging_use_deployment }}",
                    "STAGING_USE_EXPIRES_AT": "${{ inputs.staging_use_expires_at }}",
                    "STAGING_USE_RECEIPT": STAGING_USE_RECEIPT}:
            errors.append(f"{name}:staging-window: inherited ready must run only for a non-empty "
                          "input with the exact input bindings")
        step_id = begin.get("id")
        if set(begin) - {"name"} != {"id", "if", "env", "run"} or not step_id \
                or begin.get("if") != "inputs.staging_use_expires_at == '' && !inputs.deploy_staging_call" \
                or begin.get("run") != "node wrangler/scripts/staging-use-pipeline.mjs begin" or begin.get("env") != {
                    **STAGING_CONTROL_ENV, "STAGING_USE_MINUTES": "45",
                    "STAGING_USE_RECEIPT": STAGING_USE_RECEIPT}:
            errors.append(f"{name}:staging-window: standalone begin must run only for an empty input, "
                          "with a 45 minute window")
        outputs = window.get("outputs")
        expected_outputs = {"expires_at": f"${{{{ steps.{step_id}.outputs.expires_at }}}}"}
        if not step_id or outputs != expected_outputs:
            errors.append(f"{name}:staging-window: must export exactly the begin step's expires_at")
        else:
            output_name = "expires_at"
    # The consumer waits for the assert, keeps its credential rules, and never holds a lock.
    if jobs[consumer].get("needs") != "staging-window":
        errors.append(f"{name}:{consumer}: must need exactly staging-window")
    release = jobs["staging-use-release"]
    if set(release) - {"name"} != {"if", "needs", "permissions", "environment", "runs-on",
                                   "timeout-minutes", "steps"}:
        errors.append(f"{name}:staging-use-release: unexpected job keys")
    needs = release.get("needs")
    if not isinstance(needs, list) or set(needs) != {"staging-window", consumer} or len(needs) != 2:
        errors.append(f"{name}:staging-use-release: must need exactly staging-window and {consumer}")
    conjuncts = str(release.get("if") or "").split(" && ")
    expected = {"always()", "github.ref == 'refs/heads/main'", "!inputs.deploy_staging_call",
                "inputs.staging_use_expires_at == ''", f"needs.staging-window.outputs.{output_name} != ''"}
    if output_name is None or len(conjuncts) != 5 or set(conjuncts) != expected:
        errors.append(f"{name}:staging-use-release: must be always(), main-only, standalone-only and "
                      "gated on the begin output")
    if release.get("environment") != "staging":
        errors.append(f"{name}:staging-use-release: must read the staging Environment")
    if release.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:staging-use-release: must keep contents:read only")
    if str(release.get("timeout-minutes")) not in {str(n) for n in range(1, 11)}:
        errors.append(f"{name}:staging-use-release: needs a timeout of at most 10 minutes")
    if not runner_allowed("staging-use-release", release.get("runs-on")):
        errors.append(f"{name}:staging-use-release: must use the explicit ubuntu-latest runner for job "
                      "'staging-use-release'")
    rsteps = release.get("steps") or []
    if len(rsteps) != 4:
        errors.append(f"{name}:staging-use-release: must be checkout, setup-node, finish, "
                      "always receipt upload")
    else:
        checkout, node, finish, upload = rsteps
        if {key: value for key, value in upload.items() if key != "name"} != staging_receipt_upload(
                kind, "stop", STAGING_USE_RELEASE_RECEIPT):
            errors.append(f"{name}:staging-use-release: must always upload the cleanup receipt for 14 days, "
                          "failing on a missing file")
        if checkout != {"uses": STAGING_CHECKOUT_USES,
                        "with": {"persist-credentials": "false", "fetch-depth": "1"}}:
            errors.append(f"{name}:staging-use-release: checkout must be pinned without persisted credentials")
        if node != {"uses": STAGING_SETUP_NODE_USES,
                    "with": {"node-version": "22", "package-manager-cache": "false"}}:
            errors.append(f"{name}:staging-use-release: second step must be the pinned setup-node on Node 22")
        if set(finish) - {"name"} != {"if", "env", "run"} \
                or finish.get("if") != "inputs.staging_use_expires_at == '' && !inputs.deploy_staging_call" \
                or finish.get("run") != "node wrangler/scripts/staging-use-pipeline.mjs finish" or finish.get("env") != {
                    **STAGING_CONTROL_ENV,
                    "STAGING_USE_EXPIRES_AT": f"${{{{ needs.staging-window.outputs.{output_name} }}}}",
                    "STAGING_USE_RECEIPT": STAGING_USE_RELEASE_RECEIPT}:
            errors.append(f"{name}:staging-use-release: finish must run only standalone on the begin output")
    # Release never reads the caller's grant inputs outside its own standalone guard.
    body = str({**{key: value for key, value in release.items() if key not in {"if", "steps"}},
                "steps": [{key: value for key, value in step.items() if key != "if"} for step in rsteps]})
    if "inputs." in body:
        errors.append(f"{name}:staging-use-release: must never touch the caller's grant inputs")
    # Control credentials and lifecycle commands stay out of the consumer.
    consumer_text = str(jobs[consumer]).lower().replace(" ", "")
    if kind == "voice":
        # The consumer policy pins both copies, in the early and per-attempt checks.
        consumer_text = consumer_text.replace("'grant_expires_at':'${{inputs.staging_use_expires_at||needs.staging-window.outputs.expires_at}}'", "", 2)
    for marker in ("staging_use", "staging-use", "ownership_control", "staging_ownership"):
        if marker in consumer_text:
            errors.append(f"{name}:{consumer}: must not contain {marker!r} (no control credential)")
    return errors


def voice_synthetic_errors(workflow):
    """Live staging voice synthetic (docs/voice-synthetic.md).

    Runs on workflow_call (including deploy-staging) and workflow_dispatch,
    only from main, through the `voice-synthetic` environment whose single
    secret is the dedicated test bot token, on the public-hosted runner for job
    `synthetic`, behind the pinned `staging-window` assert job (needs it) and
    the standalone `staging-use-release` job (staging_callee_window_errors),
    with the called-disjoint / standalone-canonical non-cancelling group and a
    10 minute timeout. A secret-free budget refusal precedes pinned checkout
    without persisted credentials, one Run step (the only holder of the token)
    that runs the reviewed script, and the evidence upload. No wrangler, no production path,
    no staging Worker URL, no `set -x`.
    """
    name = "voice-synthetic.yml"
    errors = []
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent")
    on = workflow.get("on") or {}
    if set(on) != {"workflow_call", "workflow_dispatch"}:
        errors.append(f"{name}: triggers must be exactly workflow_call and workflow_dispatch")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    errors.extend(staging_callee_window_errors(name, workflow, "synthetic"))
    jobs = workflow.get("jobs") or {}
    if "synthetic" not in jobs:
        return errors
    job = jobs["synthetic"]
    if job.get("environment") != "voice-synthetic":
        errors.append(f"{name}:synthetic: must read only the voice-synthetic Environment")
    if job.get("if") != "github.ref == 'refs/heads/main' && (!inputs.deploy_staging_call || github.run_attempt == 1)":
        errors.append(f"{name}:synthetic: must run only from main with the required attempt guard")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:synthetic: must keep contents:read only")
    if job.get("timeout-minutes") != "13":
        errors.append(f"{name}:synthetic: timeout must stay 13 minutes")
    if not runner_allowed("synthetic", job.get("runs-on")):
        errors.append(f"{name}:synthetic: must use the explicit ubuntu-latest runner for job 'synthetic'")
    for key in ("env", "uses", "services", "container", "continue-on-error", "strategy", "concurrency"):
        if key in job:
            errors.append(f"{name}:synthetic: must not set {key}")
    steps = job.get("steps") or []
    grant_binding = {"GRANT_EXPIRES_AT": "${{ inputs.staging_use_expires_at || needs.staging-window.outputs.expires_at }}"}
    voice = None
    if len(steps) != 4:
        errors.append(f"{name}:synthetic: must be budget check, checkout, one Run step of the reviewed script, evidence upload")
    else:
        budget, checkout, voice, upload = steps
        if (set(budget) - {"name"} != {"id", "env", "run"} or budget.get("id") != "budget"
                or budget.get("env") != {**grant_binding, "VOICE_SYNTHETIC_REQUIRED": "${{ vars.VOICE_SYNTHETIC_REQUIRED }}"}):
            errors.append(f"{name}:synthetic: must check the original grant before checkout")
        anchor_output = 'now=$(date +%s)\nprintf \'started_at=%s\\n\' "$now" >> "$GITHUB_OUTPUT"\n'
        budget_run = budget.get("run", "")
        if not budget_run.startswith("set -euo pipefail\n" + anchor_output):
            errors.append(f"{name}:synthetic: must record the runner clock at the start of the first step")
        if "GITHUB_" in budget_run.replace(anchor_output, "", 1):
            errors.append(f"{name}:synthetic: budget check must only write the start time to Actions command files")
        if checkout != {"uses": STAGING_CHECKOUT_USES,
                        "with": {"persist-credentials": "false", "fetch-depth": "1",
                                 "sparse-checkout": "/scripts/staging_voice_synthetic.py\n"
                                                    "/scripts/staging_voice_smoke.py\n"
                                                    "/scripts/script_intake.py\n",
                                 "sparse-checkout-cone-mode": "false"}}:
            errors.append(f"{name}:synthetic: checkout must be pinned, sparse and wait for the budget check")
        bindings = {**grant_binding, "VOICE_JOB_ANCHOR": "${{ steps.budget.outputs.started_at }}"}
        if any(voice.get("env", {}).get(k) != v for k, v in bindings.items()):
            errors.append(f"{name}:synthetic: must use the original grant and the first step's clock")
        run = voice.get("run", "")
        if "scripts/staging_voice_synthetic.py" not in run or {"if", "continue-on-error"} & voice.keys():
            errors.append(f"{name}:synthetic: must run the reviewed script after successful setup")
        elif (voice.get("id") != "voice" or job.get("outputs") != {"exercised": "${{ steps.voice.outputs.exercised }}"}
              or (on.get("workflow_call") or {}).get("outputs") != {"exercised": {"value": "${{ jobs.synthetic.outputs.exercised }}"}}
              or run.count("exercised=true") != 1
              or not re.search(r'(?m)^  if timeout .*scripts/staging_voice_synthetic\.py --room-naming .*; then\n    printf .*exercised=true.* >> "\$GITHUB_OUTPUT"\n    exit 0$', run)):
            errors.append(f"{name}: only a completed voice scenario may attest exercise")
        if upload.get("with", {}).get("name") != (
                "voice-synthetic-${{ github.run_id }}"
                "${{ inputs.artifact_invocation != '' && format('-{0}', inputs.artifact_invocation) || '' }}"):
            errors.append(f"{name}:synthetic: evidence artifact must include the optional invocation suffix")
    for step in steps:
        if "secrets." in str(step) and step is not voice:
            errors.append(f"{name}:synthetic: only the Run step may hold a secret")
    text = str(job).lower().replace(" ", "")
    for marker in ("wrangler", "production", "staging_worker_url", "tojson(secrets", "secrets[", "set-x",
                   "setx", "xtrace", "cloudflare_api_token", "ownership_control"):
        if marker in text:
            errors.append(f"{name}:synthetic: must not contain {marker!r}")
    return errors


def help_embed_synthetic_errors(workflow):
    """Live staging /help embed smoke (docs/staging-help-embed-smoke.md).

    Runs on workflow_call (deploy-staging) and dispatch, only from main,
    through the existing `voice-synthetic` environment whose single secret
    is the dedicated test bot token (the staging product bot token never
    enters GitHub), on the public-hosted runner for job `help-embed-smoke`, with
    the called-disjoint / standalone-canonical non-cancelling group, the pinned
    `staging-window` / `staging-use-release` jobs and a 25 minute timeout (it
    builds the payload example). Exactly six steps: a binding gate (sees only
    whether the token secret is set, never its value), pinned checkout of the
    triggering commit without persisted credentials, the pinned Rust toolchain,
    payload generation from the reviewed example, one smoke step (the only
    holder of the token value) that runs the reviewed script, and the evidence
    upload. Checkout, toolchain, payload and smoke steps run only when the gate
    reports the smoke configured.
    No wrangler, no production path, no staging Worker URL, no `set -x`.
    """
    name = "help-embed-synthetic.yml"
    errors = []
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent")
    on = workflow.get("on") or {}
    if set(on) != {"workflow_call", "workflow_dispatch"}:
        errors.append(f"{name}: triggers must be exactly workflow_call and workflow_dispatch")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    errors.extend(staging_callee_window_errors(name, workflow, "help-embed-smoke"))
    jobs = workflow.get("jobs") or {}
    if "help-embed-smoke" not in jobs:
        return errors
    job = jobs["help-embed-smoke"]
    if job.get("environment") != "voice-synthetic":
        errors.append(f"{name}:help-embed-smoke: must read only the voice-synthetic Environment")
    if job.get("if") != "github.ref == 'refs/heads/main' && (!inputs.deploy_staging_call || github.run_attempt == 1)":
        errors.append(f"{name}:help-embed-smoke: must run only from main with the required attempt guard")
    if job.get("permissions") != {"contents": "read"}:
        errors.append(f"{name}:help-embed-smoke: must keep contents:read only")
    if job.get("timeout-minutes") != "25":
        errors.append(f"{name}:help-embed-smoke: timeout must stay 25 minutes")
    if not runner_allowed("help-embed-smoke", job.get("runs-on")):
        errors.append(f"{name}:help-embed-smoke: must use the explicit ubuntu-latest runner for job 'help-embed-smoke'")
    for key in ("env", "uses", "services", "container", "continue-on-error", "strategy", "concurrency"):
        if key in job:
            errors.append(f"{name}:help-embed-smoke: must not set {key}")
    steps = job.get("steps") or []
    runs = [step for step in steps if "run" in step]
    gate = steps[0] if steps else {}
    configured = "steps.gate.outputs.configured == 'true'"
    if len(steps) != 6 or len(runs) != 4 \
            or set(gate) - {"name"} != {"id", "env", "run"} \
            or gate.get("id") != "gate" or "configured" not in str(gate.get("run") or "") \
            or steps[2].get("run") != "bash .github/scripts/install-rust-toolchain.sh" \
            or steps[2].get("shell") != "bash" \
            or steps[2].get("env") != {
                "RUST_TOOLCHAIN": tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"],
                "RUST_COMPONENTS": "",
            } \
            or "help_embed_smoke_payloads" not in runs[2]["run"] \
            or "scripts/staging_help_embed_smoke.py" not in runs[-1]["run"]:
        errors.append(f"{name}:help-embed-smoke: must be binding gate, checkout, toolchain, "
                      "payload generation, one smoke step of the reviewed script, evidence upload")
    else:
        if steps[1] != {"uses": STAGING_CHECKOUT_USES, "if": configured,
                        "with": {"persist-credentials": "false", "fetch-depth": "1"}}:
            errors.append(f"{name}:help-embed-smoke: pinned checkout of the triggering commit "
                          "must wait for the binding gate to report configured")
        if '"$status" = 3' not in runs[-1]["run"]:
            # Exit 3 is the script's cleanup-failed signal; the retry loop must
            # fail on it at once so a later clean attempt cannot read green
            # over a message an earlier attempt left in the test channel.
            errors.append(f"{name}:help-embed-smoke: retry loop must fail immediately on the "
                          "cleanup-failed exit status 3")
        for step in steps[2:5]:
            if step.get("if") != configured:
                errors.append(f"{name}:help-embed-smoke: toolchain, payload and smoke steps "
                              "must run only when the gate reports configured")
                break
    for step in steps:
        if "secrets." not in str(step):
            continue
        # The gate may test only whether the secret is set (one boolean
        # expression, never the value); only the smoke step may hold it.
        gate_boolean = (step is gate and str(step).count("secrets.") == 1
                        and "secrets.TWO_VOICE_SYNTHETIC_BOT_TOKEN != ''" in str(step))
        if not gate_boolean and step is not (runs[-1] if runs else None):
            errors.append(f"{name}:help-embed-smoke: only the smoke step may hold a secret")
    text = str(job).lower().replace(" ", "")
    for marker in ("wrangler", "production", "staging_worker_url", "tojson(secrets", "secrets[", "set-x",
                   "setx", "xtrace", "cloudflare_api_token", "ownership_control"):
        if marker in text:
            errors.append(f"{name}:help-embed-smoke: must not contain {marker!r}")
    return errors


SYNTHETIC_MISSING_BINDING_RUN = {
    "staging": ('echo "::error::Staging synthetic has zero probe samples because '
                'STAGING_WORKER_URL is unset; refusing to report green"\n'
                'exit 1\n'),
    "prod-passive": ('echo "::error::Production synthetic has zero probe samples because '
                     'PRODUCTION_WORKER_URL is unset; refusing to report green"\n'
                     'exit 1\n'),
}


SYNTHETIC_WINDOW_STEP = {
    "name": "Observe the staging window without starting it", "id": "window",
    "if": "!inputs.force_fail",
    "env": {"STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}",
            "OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}",
            "STAGING_USE_RECEIPT": "${{ runner.temp }}/staging-use-observer.jsonl"},
    "run": "node wrangler/scripts/staging-use.mjs observe",
}
SYNTHETIC_STAGING_PROBE_IF = ("(vars.STAGING_WORKER_URL != '' && "
                              "steps.window.outputs.sample == 'true') || inputs.force_fail")
SYNTHETIC_STAGING_DECIDE_IF = "always() && (steps.window.outputs.sample != 'false' || inputs.force_fail)"


def synthetic_staging_observer_errors(job):
    """Only confirmed idle may suppress health sampling and incident decisions."""
    errors = []
    steps = job.get("steps") or []
    if len(steps) != 9:
        return ["synthetic-user-flow.yml:staging: must retain the observer, probe/alert and receipt steps"]
    if steps[1] != {"uses": STAGING_SETUP_NODE_USES,
                    "with": {"node-version": "24", "package-manager-cache": "false"}}:
        errors.append("synthetic-user-flow.yml:staging: must use the pinned Node setup")
    if steps[2] != SYNTHETIC_WINDOW_STEP:
        errors.append("synthetic-user-flow.yml:staging: must isolate the exact read-only observer")
    if steps[3].get("if") != SYNTHETIC_STAGING_PROBE_IF:
        errors.append("synthetic-user-flow.yml:staging: only an active window or fenced force-failure may probe")
    if steps[6].get("if") != SYNTHETIC_STAGING_DECIDE_IF:
        errors.append("synthetic-user-flow.yml:staging: idle must not decide recovery; refusal must fail closed")
    if steps[8] != {
            "name": "Retain the idle, active or refusal receipt", "if": "always() && !inputs.force_fail",
            "uses": "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
            "with": {"name": "staging-use-user-flow-${{ github.run_id }}-${{ github.run_attempt }}",
                     "path": "${{ runner.temp }}/staging-use-observer.jsonl",
                     "if-no-files-found": "error", "retention-days": "14"}}:
        errors.append("synthetic-user-flow.yml:staging: must always retain non-fixture authority evidence")
    return errors


def synthetic_user_flow_errors(workflow):
    """Five-minute user-flow synthetic (docs/synthetic-user-flow.md).

    Runs on a 5-minute schedule and manual dispatch, only from main. Staging
    observes authority in one isolated step before sampling; confirmed idle is
    unknown health, not incident recovery. Two jobs: `staging` runs the reviewed
    staging health-contract probe, `prod-passive` runs the reviewed passive
    production probe (observe and alert only, never a deploy gate). Each job
    has an optional target probe, a fail-closed error when its binding is
    absent (zero samples never read green), an always() evidence upload, an
    always() decide step, and a gated post step.
    The decide step reads recent run history with actions:read, alerts after
    two failures, and writes the event to GITHUB_OUTPUT; the post step runs
    only when an event is due so a no-op is skipped (never success), and only
    a successful post counts as delivered. The post step writes the env's
    `incident` issue with issues:write. No wrangler, no deploy route, no
    `set -x`.
    """
    name = "synthetic-user-flow.yml"
    errors = []
    if "defaults" in workflow:
        errors.append(f"{name}: workflow-level defaults must stay absent (fail-closed shell)")
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent")
    on = workflow.get("on") or {}
    if set(on) != {"schedule", "workflow_dispatch"}:
        errors.append(f"{name}: triggers must be exactly schedule and workflow_dispatch")
    else:
        schedules = on.get("schedule") or []
        if schedules != [{"cron": "*/5 * * * *"}]:
            errors.append(f"{name}: schedule must stay every 5 minutes")
        dispatch = on.get("workflow_dispatch") or {}
        inputs = (dispatch.get("inputs") or {}) if isinstance(dispatch, dict) else {}
        if set(dispatch) != {"inputs"} or set(inputs) != {"force_fail"}:
            errors.append(f"{name}: workflow_dispatch must carry only the force_fail input")
        else:
            field = inputs["force_fail"] or {}
            if field.get("type") != "boolean" or field.get("default") not in (False, "false"):
                errors.append(f"{name}: force_fail must be an opt-in boolean defaulting to false")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    if "concurrency" in workflow:
        errors.append(f"{name}: workflow queue must not couple production samples to staging waits")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"staging", "prod-passive"}:
        errors.append(f"{name}: jobs must be exactly staging and prod-passive")
        return errors
    expected_script = {"staging": "scripts/staging_health_contract_probe.py",
                       "prod-passive": "scripts/prod_passive_probe.py"}
    checked_jobs = {}
    for job_id in ("staging", "prod-passive"):
        job = jobs[job_id]
        if job_id == "staging":
            if job.get("environment") != {"name": "staging", "deployment": "false"}:
                errors.append(f"{name}:{job_id}: only the staging Environment without deployment records is allowed")
            errors.extend(synthetic_staging_observer_errors(job))
        elif "environment" in job:
            errors.append(f"{name}:{job_id}: the incident issue sink needs no Environment")
        if job.get("if") != "github.ref == 'refs/heads/main'":
            errors.append(f"{name}:{job_id}: must run only from main")
        if job.get("permissions") != {"actions": "read", "contents": "read", "issues": "write"}:
            errors.append(f"{name}:{job_id}: must keep actions:read, contents:read and issues:write only")
        expected_group = f"synthetic-user-flow-{'staging' if job_id == 'staging' else 'production'}"
        if job.get("concurrency") != {"group": expected_group, "cancel-in-progress": "false"}:
            errors.append(f"{name}:{job_id}: must use its non-cancelling per-environment job lock")
        if job.get("timeout-minutes") != "10":
            errors.append(f"{name}:{job_id}: timeout must stay 10 minutes")
        if not runner_allowed(job_id, job.get("runs-on")):
            errors.append(f"{name}:{job_id}: must use the explicit ubuntu-latest runner for job '{job_id}'")
        for key in ("env", "needs", "uses", "services", "container", "continue-on-error", "strategy", "defaults"):
            if key in job:
                errors.append(f"{name}:{job_id}: must not set {key}")
        steps = job.get("steps") or []
        # Validate the observer exactly above, then apply the unchanged
        # probe/alert credential and command restrictions to every other step.
        if job_id == "staging" and len(steps) == 9:
            steps = steps[:1] + steps[3:8]
        checked_jobs[job_id] = {**job, "steps": steps}
        if len(steps) != 6:
            errors.append(f"{name}:{job_id}: must run checkout, probe, notice, upload, decide and alert")
            continue
        checkout, probe_step, notice, upload, decide_step, alert_step = steps
        if not str(checkout.get("uses", "")).startswith("actions/checkout@") \
                or (checkout.get("with") or {}).get("persist-credentials") != "false":
            errors.append(f"{name}:{job_id}: checkout must be pinned and must not persist credentials")
        if expected_script[job_id] not in str(probe_step.get("run", "")) or "uses" in probe_step:
            errors.append(f"{name}:{job_id}: probe step must call {expected_script[job_id]}")
        expected_target = "STAGING_WORKER_URL" if job_id == "staging" else "PRODUCTION_WORKER_URL"
        if probe_step.get("id") != "probe" or expected_target not in str(probe_step.get("if", "")):
            errors.append(f"{name}:{job_id}: probe must be skipped when {expected_target} is unset")
        if notice.get("run") != SYNTHETIC_MISSING_BINDING_RUN[job_id]:
            errors.append(f"{name}:{job_id}: missing-binding notice must run exactly the "
                          "reviewed error and exit 1 command (fail closed)")
        if "shell" in notice:
            errors.append(f"{name}:{job_id}: missing-binding notice must not override shell")
        expected_notice_if = (
            f"steps.probe.outcome == 'skipped' && vars.{expected_target} == ''"
            + (" && !inputs.force_fail" if job_id == "staging" else ""))
        if job_id == "staging":
            expected_notice_if = "always() && " + expected_notice_if
        if notice.get("if") != expected_notice_if:
            errors.append(f"{name}:{job_id}: missing-binding notice must keep its probe-skipped gate")
        if "continue-on-error" in notice:
            errors.append(f"{name}:{job_id}: missing-binding notice must not set "
                          "continue-on-error (fail closed)")
        if upload.get("if") != "always()":
            errors.append(f"{name}:{job_id}: upload must run with if: always() so failures keep their artifact")
        if not str(upload.get("uses", "")).startswith("actions/upload-artifact@"):
            errors.append(f"{name}:{job_id}: must upload the run evidence artifact")
        expected_decide_if = SYNTHETIC_STAGING_DECIDE_IF if job_id == "staging" else "always()"
        if decide_step.get("if") != expected_decide_if:
            errors.append(f"{name}:{job_id}: decide step must retain its failure/idle-safe gate")
        if "scripts/synthetic_alert.py" not in str(decide_step.get("run", "")) \
                or "--decide-only" not in str(decide_step.get("run", "")):
            errors.append(f"{name}:{job_id}: decide step must call scripts/synthetic_alert.py --decide-only")
        if decide_step.get("id") != "decide":
            errors.append(f"{name}:{job_id}: decide step must expose id decide for the post gate")
        if alert_step.get("if") != "${{ !cancelled() && steps.decide.outputs.event != '' }}":
            errors.append(f"{name}:{job_id}: post step must run only when steps.decide.outputs.event != ''")
        # Without a status function GitHub adds an implicit success() &&, so
        # a failed probe would skip the post step and no ALERT would go out
        # during an outage. Keep this check even if the exact pin above moves.
        if not any(func in str(alert_step.get("if", ""))
                   for func in ("!cancelled()", "always()", "failure()", "success()")):
            errors.append(f"{name}:{job_id}: post step gate must carry a status function so GitHub does not add implicit success()")
        if "scripts/synthetic_alert.py" not in str(alert_step.get("run", "")) \
                or "--post-only" not in str(alert_step.get("run", "")):
            errors.append(f"{name}:{job_id}: alert step must call scripts/synthetic_alert.py --post-only")
        environment = "staging" if job_id == "staging" else "prod"
        job_name = JOB_NAMES[environment]
        probe_name = PROBE_STEPS[environment]
        alert_name = ALERT_STEPS[environment]
        decide_name = DECIDE_STEPS[environment]
        if job.get("name") != job_name:
            errors.append(f"{name}:{job_id}: job name must match synthetic alert history lookup")
        if probe_step.get("name") != probe_name:
            errors.append(f"{name}:{job_id}: probe step name must match synthetic alert history lookup")
        if decide_step.get("name") != decide_name:
            errors.append(f"{name}:{job_id}: decide step name must match synthetic alert history lookup")
        if alert_step.get("name") != alert_name:
            errors.append(f"{name}:{job_id}: alert step name must match synthetic alert history lookup")
        decide_env = decide_step.get("env") or {}
        if (decide_env.get("GITHUB_TOKEN") != "${{ secrets.GITHUB_TOKEN }}"
                or decide_env.get("PROBE_OUTCOME") != "${{ steps.probe.outcome }}"
                or set(decide_env) - {"GITHUB_TOKEN", "PROBE_OUTCOME", "FORCE_FAIL", "RUN_ID"}
                or "secrets." in str(decide_step.get("run", ""))):
            errors.append(f"{name}:{job_id}: decide step must pass token and outcome via env only")
        alert_env = alert_step.get("env") or {}
        if (alert_env.get("GITHUB_TOKEN") != "${{ secrets.GITHUB_TOKEN }}"
                or alert_env.get("ALERT_EVENT") != "${{ steps.decide.outputs.event }}"
                or "PROBE_OUTCOME" in alert_env
                or "secrets." in str(alert_step.get("run", ""))):
            errors.append(f"{name}:{job_id}: post step must pass token and decided event via env only")
        for step in steps:
            if step not in (decide_step, alert_step) and "secrets." in str(step):
                errors.append(f"{name}:{job_id}: only the decide and alert steps may hold a secret")
    text = str(checked_jobs).lower().replace(" ", "")
    for marker in ("wrangler", "tojson(secrets", "secrets[", "set-x", "setx", "xtrace",
                   "cloudflare_api_token", "ownership_control"):
        if marker in text:
            errors.append(f"{name}: must not contain {marker!r}")
    secrets = set(re.findall(r"secrets\.([a-z0-9_]+)", text))
    if secrets != {"github_token"}:
        errors.append(f"{name}: must read only the job-scoped GitHub token")
    return errors


# Live runs (schedule, or a dispatch left at fixture=live) and fixture proofs
# (dispatched fire/clear) are disjoint jobs, so the staging bearer never
# reaches a proof run.
SLOW_BURN_LIVE_IF = "github.ref == 'refs/heads/main' && (github.event.inputs.fixture || 'live') == 'live'"
SLOW_BURN_FIXTURE_IF = ("github.ref == 'refs/heads/main' && github.event_name == 'workflow_dispatch'"
                        " && (github.event.inputs.fixture == 'fire' || github.event.inputs.fixture == 'clear')")
SLOW_BURN_LIVE_ENV = {
    "STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}",
    "METRICS_SCRAPE_TOKEN": "${{ secrets.STAGING_METRICS_SCRAPE_TOKEN }}",
    "GH_TOKEN": "${{ secrets.GITHUB_TOKEN }}",
    "RING_PATH": "slow-burn-ring.json",
    "COVERAGE_PATH": "slow-burn-coverage.json",
    "TRACKER_DRY_RUN": "${{ github.event.inputs.dry_run }}",
}
SLOW_BURN_SAMPLE_IF = "steps.window.outputs.sample == 'true'"
SLOW_BURN_OBSERVER_STEP = {
    "name": "Observe the staging window without starting it", "id": "window",
    "env": {"STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}",
            "OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}",
            "METRICS_CONFIGURED": "${{ secrets.STAGING_METRICS_SCRAPE_TOKEN != '' }}",
            "STAGING_USE_RECEIPT": "${{ runner.temp }}/staging-use-observer.jsonl"},
    "run": ('set -euo pipefail\n'
            'if [ "$METRICS_CONFIGURED" != "true" ]; then\n'
            '  echo "::error::STAGING_METRICS_SCRAPE_TOKEN is unset; refusing a sample-free green run"\n'
            '  exit 1\n'
            'fi\n'
            'node wrangler/scripts/staging-use.mjs observe\n'),
}
SLOW_BURN_FIXTURE_ENV = {
    "GH_TOKEN": "${{ secrets.GITHUB_TOKEN }}",
    "TRACKER_FIXTURE": "${{ github.event.inputs.fixture }}",
    "TRACKER_DRY_RUN": "${{ github.event.inputs.dry_run }}",
}
# Run scripts are pinned exactly: the tracker's argparse is last-wins, so an
# appended --label, --title-prefix or --dry-run would silently override the
# pinned flags (a proof filing a real card, or a live run that never writes).
SLOW_BURN_RUN_TAIL = ('if [ "$TRACKER_DRY_RUN" = "true" ]; then\n'
                      '  args+=(--dry-run)\n'
                      'fi\n'
                      'python3 scripts/slow_burn_tracker.py "${args[@]}"\n')
SLOW_BURN_LIVE_RUN = ('set -euo pipefail\n'
                      'args=(--ring "$RING_PATH" --coverage-path "$COVERAGE_PATH" '
                      '--evidence-out slow-burn-tracker-evidence.json '
                      '--exposition-out slow-burn-exposition.prom)\n' + SLOW_BURN_RUN_TAIL)
SLOW_BURN_FIXTURE_RUN = ('set -euo pipefail\n'
                         'args=(--fixture "$TRACKER_FIXTURE" --label slow-burn-test '
                         "--title-prefix '[slow-burn-test]' --evidence-out slow-burn-tracker-evidence.json "
                         '--exposition-out slow-burn-exposition.prom)\n' + SLOW_BURN_RUN_TAIL)


def slow_burn_observer_errors(job):
    """A periodic scrape may observe authority but must never acquire it."""
    steps = job.get("steps") or []
    if len(steps) != 6 or steps[2] != SLOW_BURN_OBSERVER_STEP:
        return ["slow-burn-tracker.yml:tracker: must unconditionally observe with the exact isolated control step"]
    errors = []
    if steps[3].get("if") != SLOW_BURN_SAMPLE_IF:
        errors.append("slow-burn-tracker.yml:tracker: scrape must require a validated active window")
    if steps[4].get("if") != "${{ !cancelled() && steps.window.outputs.sample == 'true' }}":
        errors.append("slow-burn-tracker.yml:tracker: idle must not save a fresh burn cache")
    upload = steps[5]
    if upload.get("with") != {
            "name": "slow-burn-tracker-${{ github.run_id }}",
            "path": "slow-burn-tracker-evidence.json\nslow-burn-exposition.prom\n${{ runner.temp }}/staging-use-observer.jsonl\n",
            "if-no-files-found": "error", "retention-days": "14"}:
        errors.append("slow-burn-tracker.yml:tracker: must retain idle/active/refusal receipts without treating idle as health")
    return errors


def slow_burn_tracker_errors(workflow):
    """Creator-join slow-burn card filer (docs/runbook.md#alert-voice-join-slow-burn).

    Runs on a 5-minute schedule and manual dispatch, only from main, as two
    disjoint jobs. `tracker` takes the schedule and live dispatches through
    the existing `staging` environment with `deployment: false` (no
    deployment record per scrape; the main-only branch policy still applies)
    and hands STAGING_METRICS_SCRAPE_TOKEN to the script as
    METRICS_SCRAPE_TOKEN. It restores the cached burn ring and coverage
    sidecar, runs the reviewed scripts/slow_burn_tracker.py (staging scrape
    plus the checked-in slow-burn verdict, then exactly one
    file/refresh/resolve issue write), saves both and uploads the evidence
    receipt. `fixture` takes only dispatched fire/clear proofs: no
    environment, no scrape bearer, no staging URL and no ring cache, filing
    under the test label. The 5-minute cadence is load-bearing for the slow
    long-window baseline. Dispatch takes only the fixture choice and the
    dry-run flag.
    """
    name = "slow-burn-tracker.yml"
    errors = []
    if "defaults" in workflow:
        errors.append(f"{name}: workflow-level defaults must stay absent (fail-closed shell)")
    if "env" in workflow:
        errors.append(f"{name}: workflow-level env must stay absent")
    on = workflow.get("on") or {}
    if set(on) != {"schedule", "workflow_dispatch"}:
        errors.append(f"{name}: triggers must be exactly schedule and workflow_dispatch")
    else:
        schedules = on.get("schedule") or []
        if schedules != [{"cron": "*/5 * * * *"}]:
            errors.append(f"{name}: schedule must stay every 5 minutes")
        dispatch = on.get("workflow_dispatch") or {}
        inputs = (dispatch.get("inputs") or {}) if isinstance(dispatch, dict) else {}
        if set(dispatch) != {"inputs"} or set(inputs) != {"fixture", "dry_run"}:
            errors.append(f"{name}: workflow_dispatch must carry only the fixture and dry_run inputs")
        else:
            fixture = inputs["fixture"] or {}
            if (fixture.get("type") != "choice"
                    or fixture.get("options") != ["live", "fire", "clear"]
                    or fixture.get("default") != "live"):
                errors.append(f"{name}: fixture must be a live/fire/clear choice defaulting to live")
            dry_run = inputs["dry_run"] or {}
            if dry_run.get("type") != "boolean" or dry_run.get("default") not in (False, "false"):
                errors.append(f"{name}: dry_run must be an opt-in boolean defaulting to false")
    if workflow.get("permissions") != {}:
        errors.append(f"{name}: top-level permissions must stay empty")
    if workflow.get("concurrency") != {"group": "slow-burn-tracker", "cancel-in-progress": "false"}:
        errors.append(f"{name}: must use its own slow-burn-tracker group without cancelling")
    jobs = workflow.get("jobs") or {}
    if set(jobs) != {"tracker", "fixture"}:
        errors.append(f"{name}: jobs must be exactly tracker and fixture")
        return errors
    shapes = (("tracker", "slow-burn tracker", SLOW_BURN_LIVE_IF, SLOW_BURN_LIVE_RUN, 6, 3),
              ("fixture", "slow-burn fixture proof", SLOW_BURN_FIXTURE_IF, SLOW_BURN_FIXTURE_RUN, 3, 1))
    for job_id, title, condition, command, step_count, run_index in shapes:
        job = jobs[job_id]
        if job.get("name") != title:
            errors.append(f"{name}:{job_id}: job name must stay {title}")
        if job.get("if") != condition:
            errors.append(f"{name}:{job_id}: must keep its main-only {job_id} run condition")
        if job.get("permissions") != {"contents": "read", "issues": "write"}:
            errors.append(f"{name}:{job_id}: must keep contents:read plus issues:write only")
        if job.get("timeout-minutes") != "10":
            errors.append(f"{name}:{job_id}: timeout must stay 10 minutes")
        if not runner_allowed(job_id, job.get("runs-on")):
            errors.append(f"{name}:{job_id}: must use the explicit ubuntu-latest runner for job '{job_id}'")
        for key in ("env", "needs", "uses", "services", "container", "continue-on-error", "strategy", "defaults"):
            if key in job:
                errors.append(f"{name}:{job_id}: must not set {key}")
        # Only the exact control-only observer may name the ownership client.
        # Its full shape is pinned below; all other steps retain the prohibition.
        restricted = {**job, "steps": [step for step in job.get("steps") or []
                                      if step != SLOW_BURN_OBSERVER_STEP]}
        text = str(restricted).lower().replace(" ", "")
        for marker in ("wrangler", "production", "tojson(secrets", "secrets[", "set-x", "setx", "xtrace",
                       "cloudflare_api_token", "ownership_control"):
            if marker in text:
                errors.append(f"{name}:{job_id}: must not contain {marker!r}")
        steps = job.get("steps") or []
        if len(steps) != step_count:
            errors.append(f"{name}:{job_id}: must keep exactly {step_count} steps")
            continue
        checkout, run_step, upload = steps[0], steps[run_index], steps[-1]
        if not str(checkout.get("uses", "")).startswith("actions/checkout@") \
                or checkout.get("with") != {"persist-credentials": "false", "fetch-depth": "1"}:
            errors.append(f"{name}:{job_id}: checkout must be pinned, must not persist credentials, "
                          "and must not set ref or repository")
        if run_step.get("run") != command or "uses" in run_step:
            errors.append(f"{name}:{job_id}: run step must run exactly the reviewed tracker command, "
                          "with inputs passed via env only")
        if job_id == "tracker":
            errors.extend(slow_burn_observer_errors(job))
        elif "if" in run_step:
            errors.append(f"{name}:{job_id}: run step must not set if (fail closed)")
        if "shell" in run_step:
            errors.append(f"{name}:{job_id}: run step must not override shell (fail closed)")
        if "continue-on-error" in run_step:
            errors.append(f"{name}:{job_id}: run step must not set continue-on-error (fail closed)")
        if upload.get("if") != "always()":
            errors.append(f"{name}:{job_id}: upload must run with if: always() so failures keep their artifact")
        if not str(upload.get("uses", "")).startswith("actions/upload-artifact@"):
            errors.append(f"{name}:{job_id}: must upload the run evidence artifact")
        for step in steps:
            if step is not run_step and not (job_id == "tracker" and step == SLOW_BURN_OBSERVER_STEP) and "secrets." in str(step):
                errors.append(f"{name}:{job_id}: only the run and exact control observer steps may hold a secret")

    live = jobs["tracker"]
    # The existing staging Environment holds STAGING_METRICS_SCRAPE_TOKEN.
    # deployment: false skips only the deployment record; the branch policy,
    # reviewers and wait timers still gate the job.
    if live.get("environment") != {"name": "staging", "deployment": "false"}:
        errors.append(f"{name}:tracker: must read the existing staging Environment with deployment: false")
    live_secrets = set(re.findall(r"secrets\.([a-z0-9_]+)", str(live).lower()))
    if live_secrets != {"staging_metrics_scrape_token", "staging_ownership_control_token", "github_token"}:
        errors.append(f"{name}:tracker: must read only the staging scrape/control bearers and the GitHub token")
    live_steps = live.get("steps") or []
    if len(live_steps) == 6:
        restore, track, save = live_steps[1], live_steps[3], live_steps[4]
        # Split restore/save: a full actions/cache step restores in its main
        # phase, so the save step would overwrite the tracker's fresh ring with
        # the stale cached copy before saving it back.
        restore_with = restore.get("with") or {}
        if (not str(restore.get("uses", "")).startswith("actions/cache/restore@")
                or "slow-burn-ring-v1-" not in str(restore_with.get("key", ""))
                or "slow-burn-ring-v1-" not in str(restore_with.get("restore-keys", ""))):
            errors.append(f"{name}:tracker: ring restore must use actions/cache/restore "
                          "with the rotating key and prefix fallback")
        save_with = save.get("with") or {}
        if (not str(save.get("uses", "")).startswith("actions/cache/save@")
                or "slow-burn-ring-v1-" not in str(save_with.get("key", ""))
                or "restore-keys" in save_with):
            errors.append(f"{name}:tracker: ring save must use actions/cache/save "
                          "with the rotating key and no restore")
        if save.get("if") != "${{ !cancelled() && steps.window.outputs.sample == 'true' }}":
            errors.append(f"{name}:tracker: ring save requires an active window and must not run when cancelled")
        if track.get("env") != SLOW_BURN_LIVE_ENV:
            errors.append(f"{name}:tracker: track step must pass exactly the staging url, the staging "
                          "scrape bearer, the GitHub token, the cache paths and the dry-run flag via env")

    fixture = jobs["fixture"]
    # Proof runs bind no Environment, so they cannot read the staging bearer.
    if "environment" in fixture:
        errors.append(f"{name}:fixture: proof runs must bind no Environment")
    fixture_text = str(fixture).lower().replace(" ", "")
    for marker in ("staging", "metrics_scrape_token", "actions/cache", "--ring", "--coverage-path"):
        if marker in fixture_text:
            errors.append(f"{name}:fixture: proof runs must not reach {marker!r}")
    if set(re.findall(r"secrets\.([a-z0-9_]+)", fixture_text)) != {"github_token"}:
        errors.append(f"{name}:fixture: must read only the GitHub token")
    fixture_steps = fixture.get("steps") or []
    if len(fixture_steps) == 3 and fixture_steps[1].get("env") != SLOW_BURN_FIXTURE_ENV:
        errors.append(f"{name}:fixture: proof step must take only the GitHub token and the "
                      "dispatch inputs via env")
    return errors


FIVE_MINUTE_SCHEDULERS = ("slow-burn-tracker.yml", "synthetic-user-flow.yml")


def scheduled_binding_audit_errors(workflows):
    """Five-minute watchers must fail closed on missing bindings.

    Both `*/5` schedules exist to watch production health every five
    minutes; an unconfigured watcher that warns and exits green reads as a
    clean bill of health forever. The audit pins the `*/5` inventory (a new
    five-minute watcher needs its fail-closed entry here) and each
    watcher's fail-closed unconfigured path: slow-burn's tracker step
    hands both bindings to scripts/slow_burn_tracker.py, which exits 1
    with an ::error:: naming the unset binding (proved below against the
    reviewed script, and pinned per binding in
    scripts/test_slow_burn_tracker.py). The unconditional control observer
    also checks scrape-token presence; only its validated active output opens
    the scrape gate, never a tolerated failure. Synthetic's missing-binding
    notice keeps its probe-skipped gate and fails the job with an
    ::error:: naming the unset target var, with no continue-on-error.
    """
    name = "scheduled-binding-audit"
    errors = []
    five_min = sorted(
        path for path, workflow in workflows.items()
        for slot in ((workflow.get("on") or {}).get("schedule") or [])
        if isinstance(slot, dict) and slot.get("cron") == "*/5 * * * *")
    if five_min != sorted(FIVE_MINUTE_SCHEDULERS):
        errors.append(
            f"{name}: */5 schedules must stay exactly "
            f"{', '.join(sorted(FIVE_MINUTE_SCHEDULERS))} (a new five-minute "
            "watcher needs its fail-closed audit entry)")
        return errors
    slow_burn_workflow = workflows.get("slow-burn-tracker.yml") or {}
    if "defaults" in slow_burn_workflow:
        errors.append(f"{name}: slow-burn-tracker.yml: workflow-level defaults must "
                      "stay absent (fail-closed shell)")
    tracker = (slow_burn_workflow.get("jobs") or {}).get("tracker") or {}
    if "defaults" in tracker:
        errors.append(f"{name}: slow-burn-tracker.yml:tracker: job-level defaults "
                      "must stay absent (fail-closed shell)")
    runs = [step for step in tracker.get("steps") or []
            if "scripts/slow_burn_tracker.py" in str(step.get("run", ""))]
    if len(runs) != 1:
        errors.append(f"{name}: slow-burn-tracker.yml: tracker job must invoke "
                      "scripts/slow_burn_tracker.py exactly once")
    else:
        handoff = runs[0].get("env") or {}
        if "STAGING_WORKER_URL" not in handoff or "METRICS_SCRAPE_TOKEN" not in handoff:
            errors.append(f"{name}: slow-burn-tracker.yml: tracker step must hand both "
                          "bindings to the tracker script via env")
        if runs[0].get("if") != SLOW_BURN_SAMPLE_IF:
            errors.append(f"{name}: slow-burn-tracker.yml: tracker step must require the validated active window")
        errors.extend(slow_burn_observer_errors(tracker))
        if "shell" in runs[0]:
            errors.append(f"{name}: slow-burn-tracker.yml: tracker step must not "
                          "override shell")
        if "continue-on-error" in runs[0]:
            errors.append(f"{name}: slow-burn-tracker.yml: tracker step must not set "
                          "continue-on-error (fail closed)")
    with tempfile.TemporaryDirectory() as tmp:
        evidence = str(Path(tmp) / "evidence.json")
        expo = str(Path(tmp) / "expo.prom")
        with patch("sys.stdout") as stdout:
            code = _TRACKER_MODULE.main(
                ["--evidence-out", evidence, "--exposition-out", expo],
                {"GITHUB_REPOSITORY": "TogetherWeOwn/two-bot-next",
                 "GITHUB_RUN_ID": "0",
                 "GITHUB_SERVER_URL": "https://github.com",
                 "GH_TOKEN": "audit-token",
                 "STAGING_WORKER_URL": "", "METRICS_SCRAPE_TOKEN": ""})
        writes = stdout.write.call_args_list
        out = writes[0].args[0] if writes else ""
        if (code == 0 or "::error::" not in out
                or "STAGING_WORKER_URL" not in out
                or "METRICS_SCRAPE_TOKEN" not in out):
            errors.append(f"{name}: slow-burn-tracker.yml: an unconfigured tracker run "
                          "must exit non-zero with an ::error:: naming the unset bindings")
    synthetic_workflow = workflows.get("synthetic-user-flow.yml") or {}
    if "defaults" in synthetic_workflow:
        errors.append(f"{name}: synthetic-user-flow.yml: workflow-level defaults must "
                      "stay absent (fail-closed shell)")
    synthetic = synthetic_workflow.get("jobs") or {}
    targets = (("staging", "STAGING_WORKER_URL"),
               ("prod-passive", "PRODUCTION_WORKER_URL"))
    for job_id, target in targets:
        job = synthetic.get(job_id) or {}
        if "defaults" in job:
            errors.append(f"{name}: synthetic-user-flow.yml:{job_id}: job-level defaults "
                          "must stay absent (fail-closed shell)")
        steps = job.get("steps") or []
        notices = [step for step in steps
                   if str(step.get("name", "")).startswith("Fail closed when the ")]
        if len(notices) != 1:
            errors.append(f"{name}: synthetic-user-flow.yml:{job_id}: must keep its "
                          "missing-binding notice step")
            continue
        if notices[0].get("run") != SYNTHETIC_MISSING_BINDING_RUN[job_id]:
            errors.append(f"{name}: synthetic-user-flow.yml:{job_id}: missing-binding "
                          f"notice must run exactly the reviewed ::error:: naming {target} "
                          "and exit 1 command")
        if "shell" in notices[0]:
            errors.append(f"{name}: synthetic-user-flow.yml:{job_id}: missing-binding "
                          "notice must not override shell")
        notice_if = str(notices[0].get("if", ""))
        if "steps.probe.outcome" not in notice_if or target not in notice_if:
            errors.append(f"{name}: synthetic-user-flow.yml:{job_id}: missing-binding "
                          f"notice must keep its probe-skipped gate on {target}")
        if "continue-on-error" in notices[0]:
            errors.append(f"{name}: synthetic-user-flow.yml:{job_id}: missing-binding "
                          "notice must not set continue-on-error (fail closed)")
    return errors


# The only Environments that hold the Cloudflare deploy pair. The pair is
# Environment-scoped (no repository-scope copy), so a job may read it only
# from inside one of these Environments.
CLOUDFLARE_ENVIRONMENTS = ("staging", "production")
STAGING_ONLY_CLOUDFLARE_SECRETS = {"staging_cloudflare_api_token", "production_probe_cloudflare_api_token"}


# One `${{ }}` body; a `}}` inside a quoted string does not end it, as in the runner.
WORKFLOW_EXPRESSION = re.compile(r"\$\{\{((?:'(?:[^']|'')*'(?!')|[^'}]|\}(?!\}))*)\}\}")


def secret_expression_names(value):
    """Lowered secret names read in `${{ }}` expressions under value, and whether any read is dynamic.

    Strings and whitespace are dropped, then every `secrets` token must be followed by `.name`;
    `secrets[...]`, `toJSON(secrets)`, `secrets.*` and `format('{0}', secrets)` are dynamic.
    """
    names, dynamic = set(), False
    stack = [value]
    while stack:
        item = stack.pop()
        if isinstance(item, dict):
            stack.extend((*item.keys(), *item.values()))
        elif isinstance(item, (list, tuple, set)):
            stack.extend(item)
        elif isinstance(item, str):
            for expression in WORKFLOW_EXPRESSION.findall(item):
                expression = re.sub(r"'(?:[^']|'')*'(?!')", "''", expression.lower())
                expression = re.sub(r"\s", "", expression)
                for match in re.finditer(r"(?<![a-z0-9_.\-])secrets(?![a-z0-9_\-])(\.[a-z0-9_\-]+)?", expression):
                    if match.group(1):
                        names.add(match.group(1)[1:])
                    else:
                        dynamic = True
    return names, dynamic


def cloudflare_environment_errors(workflows):
    """The Cloudflare pair is readable only inside its Environments.

    `CLOUDFLARE_API_TOKEN` / `CLOUDFLARE_ACCOUNT_ID` live in the `staging`
    and `production` Environment secret stores and nowhere else: a job that
    references either secret without declaring one of those Environments
    could only have read it at repository scope, the placement this pin
    keeps retired. The two pinned recovery calls must pass the secret names.
    Their callee graph pins constrain the actual reads to the protected jobs.
    """
    errors = []
    for name, workflow in workflows.items():
        for job_id, job in (workflow.get("jobs") or {}).items():
            if not isinstance(job, dict):
                continue
            references = job
            if (name == "deploy-production.yml" and job_id in PRODUCTION_RECOVERY_CALL_JOBS
                    and job.get("uses") == REUSABLE_CALLS[name, job_id]
                    and job.get("secrets") == PRODUCTION_RECOVERY_SECRET_BINDINGS):
                references = {key: value for key, value in job.items() if key != "secrets"}
            # The workflow-level `env` reaches every job, so scan it with each job.
            names, dynamic = secret_expression_names((references, workflow.get("env")))
            environment = job.get("environment")
            if isinstance(environment, dict):
                environment = environment.get("name")
            # #3051: the staging Environment holds a token scoped to the staging
            # Workers (STAGING_CLOUDFLARE_API_TOKEN) and a read-only production
            # metadata probe; the account-wide deploy token never reaches staging.
            # GitHub resolves secret names case-insensitively, so names are lowered.
            if dynamic:
                errors.append(f"{name}:{job_id}: dynamic secret access hides which secret a job reads")
            if environment == "staging" and "cloudflare_api_token" in names:
                errors.append(f"{name}:{job_id}: staging jobs must use STAGING_CLOUDFLARE_API_TOKEN, "
                              "never the production deploy token")
            if environment != "staging" and names & STAGING_ONLY_CLOUDFLARE_SECRETS:
                errors.append(f"{name}:{job_id}: the staging Cloudflare tokens are readable only "
                              "from the staging environment")
            if not names & {"cloudflare_api_token", "cloudflare_account_id"}:
                continue
            if environment not in CLOUDFLARE_ENVIRONMENTS:
                errors.append(f"{name}:{job_id}: Cloudflare secrets are Environment-scoped; "
                              "the job must declare the staging or production environment")
    return errors


def measurement_deploy_scan_text(job_id, job):
    """Exclude only the reviewed step bindings and the literal capture invocation."""
    index, capture = {"staging-window": (2, None), "staging-use-release": (2, None),
                      "measurement-before": (2, "before"), "measurement-after": (5, "after"),
                      "measurement-final": (6, "final")}[job_id]
    steps = job.get("steps", [])
    if not isinstance(steps, list) or len(steps) <= index or not isinstance(steps[index], dict):
        return str(job).lower()
    step = steps[index]
    env, script = step.get("env", {}), step.get("run")
    if not isinstance(env, dict) or not isinstance(script, str):
        return str(job).lower()
    lines = script.splitlines()
    allowed = {"STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}"}
    if capture:
        command = ('node wrangler/scripts/voice-rest-measurement.mjs capture --metadata "$RUNNER_TEMP/voice-metadata.json"'
                   f' --metrics-url "$STAGING_WORKER_URL" --out "$RUNNER_TEMP/voice-{capture}.json"')
        if command not in lines:
            return str(job).lower()
        lines.remove(command)
        # The production origin is a refuse-list value, not a deploy target.
        allowed["PRODUCTION_WORKER_URL"] = "${{ vars.PRODUCTION_WORKER_URL }}"
    else:
        phase = "begin" if job_id == "staging-window" else "finish"
        if script != f"node wrangler/scripts/staging-use-pipeline.mjs {phase}":
            return str(job).lower()
    sanitized = dict(step, run="\n".join(lines),
                     env={key: value for key, value in env.items() if (key, value) not in allowed.items()})
    return str(dict(job, steps=[*steps[:index], sanitized, *steps[index + 1:]])).lower()


# Existing expression-only groups with fixed disjoint results. An expression
# with a disjoint literal prefix needs no separate entry.
DISJOINT_PRE_REAPER_EXPRESSIONS = {
    (file, None): "${{ (inputs.deploy_staging_call || inputs.staging_use_expires_at != '') && "
                  f"format('staging-{consumer}-consumer-{{0}}', github.run_id) || 'staging-lifecycle' }}}}"
    for file, consumer in (("help-embed-synthetic.yml", "help"), ("voice-synthetic.yml", "voice"))
}
DISJOINT_PRE_REAPER_EXPRESSIONS.update({
    (MEASUREMENT, None): measurement_queue("staging-lifecycle")["group"],
    (STAGING_SOAK, None): "${{ github.run_attempt == 1 && github.ref == 'refs/heads/main' && "
                          "github.ref_protected && 'staging-lifecycle' || "
                          "format('staging-soak-refused-{0}-{1}', github.run_id, github.run_attempt) }}",
    ("staging-voice-move.yml", None): "${{ inputs.verify_lease && github.ref == 'refs/heads/main' && "
                                    "github.ref_protected && github.run_attempt == 1 && 'staging-lifecycle' || "
                                    "format('staging-voice-move-refused-{0}-{1}', github.run_id, github.run_attempt) }}",
    ("staging-automod-preview.yml", None): (
        "${{ inputs.rehearse && github.repository_id == '1396224242' && github.ref == 'refs/heads/main' && "
        "github.workflow_ref == 'TogetherWeOwn/two-bot-next/.github/workflows/staging-automod-preview.yml@refs/heads/main' && "
        "github.event_name == 'workflow_dispatch' && github.ref_protected && github.run_attempt == 1 && "
        "'staging-lifecycle' || format('staging-automod-refused-{0}-{1}', github.run_id, github.run_attempt) }}"
    ),
    ("pipeline-benchmark.yml", None): "${{ github.workflow }}-pipeline-benchmark-"
                                     "${{ github.event.pull_request.number || github.ref }}",
    ("deploy-production.yml", None): PRODUCTION_RELEASE_GROUP,
    ("deploy-production.yml", "production"): PRODUCTION_GROUP,
    ("deploy-music-production.yml", None): "${{ startsWith(inputs.action, 'catalogue-') && 'music-catalogue' || 'deploy-music' }}",
})


def staging_pre_reaper_errors(workflows):
    errors = dormant_pre_reaper_errors(workflows)
    for file, workflow in workflows.items():
        if file == PRE_REAPER:
            continue
        for job, node in ((None, workflow), *workflow.get("jobs", {}).items()):
            if "concurrency" not in node:
                continue
            lock = node["concurrency"]
            group = lock.get("group", "") if isinstance(lock, dict) else lock
            prefix, expression, _ = group.casefold().strip().partition("${{")
            if not expression:
                may_collide = prefix == PRE_REAPER_QUEUE
            elif not PRE_REAPER_QUEUE.startswith(prefix):
                may_collide = False
            else:
                may_collide = DISJOINT_PRE_REAPER_EXPRESSIONS.get((file, job)) != group
            if may_collide:
                errors.append(f"{file}: the PRE sweep queue must remain exclusive")
    return errors


def workflow_policy_errors(workflows):
    errors = []
    errors.extend(staging_pre_reaper_errors(workflows))
    errors.extend(cloudflare_environment_errors(workflows))
    errors.extend(staging_gateway_injection_errors(workflows))
    errors.extend(staging_error_rate_gate_errors(workflows))
    errors.extend(staging_fault_injection_errors(workflows))
    errors.extend(scheduled_binding_audit_errors(workflows))
    # Fail closed on new workflows/jobs, including reusable-workflow alternatives.
    # An intentional addition needs an explicit policy change and independent review.
    measurement = is_measurement_caller(workflows.get(MEASUREMENT), STAGING_LIFECYCLE_GROUP)
    if not measurement:
        errors.append(f"{MEASUREMENT}: dispatch, lock, guards or staging authority changed")
    if not admitted_soak(workflows):
        errors.append("staging soak must retain the exact caller, grant, lock and evidence handoff")
    if set(workflows) != set(JOB_INVENTORY):
        errors.append("workflow inventory changed")
    # Every allowed reusable call must still exist with its pinned ref:
    # converting a caller to an ordinary job keeps the inventory intact
    # while evading the ref checks below, which only fire when `uses` is
    # present. Same for the PR-size activation conditions.
    for (name, job_id), expected_uses in REUSABLE_CALLS.items():
        job = workflows.get(name, {}).get("jobs", {}).get(job_id)
        if job is None:
            errors.append(f"{name}:{job_id}: missing reusable call")
        elif job.get("uses") != expected_uses:
            errors.append(f"{name}:{job_id}: reusable call missing or retargeted")
    for (name, job_id), expected_if in PR_SIZE_IF_CONDITIONS.items():
        job = workflows.get(name, {}).get("jobs", {}).get(job_id)
        if job is None:
            errors.append(f"{name}:{job_id}: missing PR-size job")
        elif job.get("if") != expected_if:
            errors.append(f"{name}:{job_id}: PR-size activation condition changed")
    pr_size_jobs = workflows.get("pr-size.yml", {}).get("jobs", {})
    gate = workflows.get("supply-chain.yml", {}).get("jobs", {}).get("pr-size-gate", {})
    if gate.get("name") != "pr-size-gate" or gate.get("with") != PR_SIZE_GATE_INPUTS:
        errors.append("supply-chain.yml:pr-size-gate: required job name or caller inputs changed")
    if {"needs", "continue-on-error"} & gate.keys():
        errors.append("supply-chain.yml:pr-size-gate: required verdict must stay independent")
    if "with" in pr_size_jobs.get("pr-size-weekly", {}):
        errors.append("pr-size.yml:pr-size-weekly: weekly tally must use the reusable defaults")
    for name, workflow in workflows.items():
        jobs = workflow.get("jobs", {})
        if set(jobs) != JOB_INVENTORY.get(name, set()):
            errors.append(f"{name}: job inventory changed")
        if name == "deploy-production.yml":
            errors.extend(production_errors(workflow))
            errors.extend(production_schema_gate_errors(workflow))
            errors.extend(production_roles_gate_errors(workflow))
            errors.extend(production_error_rate_gate_errors(workflow))
            errors.extend(production_deploy_id_errors(workflow))
            continue
        if name == STAGING_SOAK:
            continue  # Exact staging-only graph pinned by admitted_soak.
        if name == "deploy-staging.yml":
            errors.extend(staging_dispatch_errors(workflow))
            errors.extend(staging_active_errors(workflow))
            errors.extend(staging_pinned_sha_errors(workflows))
            errors.extend(staging_deploy_identity_errors(workflow))
            errors.extend(staging_deploy_id_errors(workflow))
            errors.extend(soak_hold_errors(workflow))
            errors.extend(pinned_history_guard_errors(workflow))
            errors.extend(user_flow_synthetic_errors(workflow))
            errors.extend(staging_full_window_errors(workflow))
            errors.extend(schema_gate_errors(workflow))
            errors.extend(roles_gate_errors(workflow))
        if name == "release.yml":
            errors.extend(release_errors(workflow))
        if name == "daily-digest.yml":
            # Pinned shape above; the generic environment/marker scan below
            # would flag its production probe URL and Deployment fallback reads.
            errors.extend(daily_digest_errors(workflow))
            continue
        if name == "voice-synthetic.yml":
            # Pinned shape above; the generic environment scan below would
            # flag its voice-synthetic Environment binding.
            errors.extend(voice_synthetic_errors(workflow))
            continue
        if name == "help-embed-synthetic.yml":
            # Pinned shape above; the generic environment scan below would
            # flag its help-embed-synthetic Environment binding.
            errors.extend(help_embed_synthetic_errors(workflow))
            continue
        if name == "synthetic-user-flow.yml":
            # Pinned shape above; the generic environment/marker scan below
            # would flag its probe paths.
            errors.extend(synthetic_user_flow_errors(workflow))
            continue
        if name == "slow-burn-tracker.yml":
            # Pinned shape above; the generic environment/marker scan below
            # would flag its staging binding and staging probe URL.
            errors.extend(slow_burn_tracker_errors(workflow))
            continue
        if name == "staging-rollback-drill.yml":
            # Manual drill (TOG-14008): pinned shape above; the generic
            # environment/marker scan below would flag its staging binding.
            errors.extend(staging_rollback_drill_errors(workflow))
            continue
        if name == "staging-container-drill.yml":
            # Manual container drill: pinned shape above; the generic
            # environment/marker scan below would flag its staging binding
            # and the wrangler binary path the reviewed script drives.
            errors.extend(staging_container_drill_errors(workflow))
            continue
        if name == "staging-events-read.yml":
            # Manual read-only events read: pinned shape above; the generic
            # environment scan below would flag its Environment binding.
            errors.extend(staging_events_read_errors(workflow))
            continue
        if name == "staging-privacy-verify-read.yml":
            # Manual read-only privacy verification read: pinned shape above;
            # the generic environment scan below would flag its Environment
            # binding.
            errors.extend(staging_privacy_verify_read_errors(workflow))
            continue
        if name == "staging-retention-census.yml":
            # Manual read-only retention census: pinned shape above; the
            # generic environment scan below would flag its Environment
            # binding.
            errors.extend(staging_retention_census_errors(workflow))
            continue
        if name == "staging-fixture-census.yml":
            # Manual read-only fixture census: pinned shape above; the
            # generic environment scan below would flag its Environment
            # binding.
            errors.extend(staging_fixture_census_errors(workflow))
            continue
        if name == "staging-recovery-capture.yml":
            errors.extend(staging_recovery_capture_errors(workflow))
            continue
        if name == "staging-mcp-proveout.yml":
            # Manual read-only authenticated MCP prove-out: pinned shape
            # above; the generic environment scan below would flag its
            # staging Environment binding.
            errors.extend(staging_mcp_proveout_errors(workflow))
            continue
        if name == "staging-web-jobs-qualify.yml":
            # Manual Web Jobs qualification inside a finite staging window:
            # pinned to the reviewed fixture; the generic environment scan
            # below would flag its staging Environment binding.
            contract = Path(__file__).parent / "fixtures/staging_web_jobs_qualify_workflow.json"
            if workflow != json.loads(contract.read_text()):
                errors.append(f"{name}: expected the reviewed dispatch, window, signed checks and cleanup steps")
            continue
        if name == "staging-voice-move.yml":
            contract = Path(__file__).parent / "fixtures/staging_voice_move_workflow.json"
            if workflow != json.loads(contract.read_text()):
                errors.append(f"{name}: expected the reviewed dispatch, lease and cleanup steps")
            continue
        if name == "staging-automod-preview.yml":
            contract = Path(__file__).parent / "fixtures/staging_automod_preview_workflow.json"
            if workflow != json.loads(contract.read_text()):
                errors.append(f"{name}: expected the default-off protected staging dispatch")
            continue
        if name == "build-predecessor.yml":
            contract = Path(__file__).parent / "fixtures/build_predecessor_workflow.json"
            if workflow != json.loads(contract.read_text()):
                errors.append(f"{name}: expected the pinned protected workflow")
            continue
        if name == PRE_REAPER:
            continue  # Exact job and caller closure pinned by staging_pre_reaper_errors.
        if name == "gradual-promote-proof.yml":
            # Manual gradual-promote proof caller (passive until the fixture
            # lands): pinned shape above; the generic environment/marker
            # scan below would flag its staging binding and Cloudflare pair.
            errors.extend(gradual_promote_proof_errors(workflow))
            continue
        if name == "staging-migrate.yml":
            # Manual runner: pinned shape above, not the
            # staging-deploy policy. The generic environment/marker scan
            # below would flag its staging-migrate Environment binding.
            errors.extend(staging_migrate_errors(workflow))
            continue
        if name == "production-migrate.yml":
            # Manual production runner: pinned shape above, not the
            # staging-deploy policy. The generic environment/marker scan
            # below would flag its production-migrate Environment binding.
            errors.extend(production_migrate_errors(workflow))
            continue
        if name == "test-site-sweep.yml":
            graph = hashlib.sha256(json.dumps(workflow, sort_keys=True).encode()).hexdigest()
            if graph != "339b778c7a57363bb481ff3a8b303319bef31d53b44dd0166982cbebc4783043":
                errors.append(f"{name}: protected test-site sweep graph changed")
            continue
        if name in MUSIC_GRAPHS:
            if hashlib.sha256(json.dumps(workflow, sort_keys=True).encode()).hexdigest() != MUSIC_GRAPHS[name]:
                errors.append(f"{name}: reviewed music deploy graph changed")
            continue
        if name in ("deploy-production-recovery.yml", "deploy-production-interrupted.yml"):
            expected = (PRODUCTION_RECOVERY_GRAPH if name == "deploy-production-recovery.yml"
                        else PRODUCTION_INTERRUPTED_GRAPH)
            graph = hashlib.sha256(json.dumps(workflow, sort_keys=True).encode()).hexdigest()
            if graph != expected:
                errors.append(f"{name}: protected recovery graph changed")
            continue
        if name == "staging-ownership-status.yml":
            # Manual read-only ownership status read: pinned shape above;
            # the generic environment scan below would flag its staging
            # Environment binding.
            errors.extend(staging_ownership_status_errors(workflow))
            continue
        if name == "production-statbot-backfill.yml":
            graph = hashlib.sha256(json.dumps(workflow, sort_keys=True).encode()).hexdigest()
            if graph != "dd9b304b5e3f34d19065752f478dd5d4dd07787d890f5cadfaede059d5116822":
                errors.append(f"{name}: reviewed backfill protection graph changed")
            continue
        if name == "production-ownership-status.yml":
            contract = Path(__file__).parent / "fixtures/production_ownership_status_workflow.json"
            if workflow != json.loads(contract.read_text()):
                errors.append(f"{name}: expected the reviewed protected GET-only job graph")
            continue
        if name == "staging-ownership-reconcile.yml":
            graph = hashlib.sha256(json.dumps(workflow, sort_keys=True).encode()).hexdigest()
            if graph != "2a7b6606efe3ad00f2fa64d0f5c67fa2256f9ffe07af9c1e33b414d474792d59":
                errors.append(f"{name}: protected staging handoff graph changed")
            continue
        for job_id, job in jobs.items():
            if name == "deploy-staging.yml" and job_id == "schema-gate":
                continue  # pre-deploy drift gate: pinned by schema_gate_errors above;
                # the generic environment scan below would flag its plan binding
            if name == "deploy-staging.yml" and job_id == "roles-gate":
                continue  # pre-deploy role-drift gate: pinned by roles_gate_errors above;
                # the generic environment scan below would flag its plan binding
            if name == "deploy-staging.yml" and job_id == "deploy":
                continue  # the live deploy route: pinned by the staging checks above
            if name == "deploy-staging.yml" and job_id == "soak-hold":
                continue  # rehearsal-deferral gate: pinned by soak_hold_errors above
            if name == "deploy-staging.yml" and job_id == "pinned-history-guard":
                continue  # pinned-drill verdict: pinned by pinned_history_guard_errors above
            if name == "deploy-staging.yml" and job_id == "user-flow-synthetic":
                continue  # read-only exact-SHA probe: pinned by user_flow_synthetic_errors above
            if name == "deploy-staging.yml" and job_id == "staging-use-release":
                continue  # window stop: pinned by staging_full_window_errors above
            if name == "deploy-staging.yml" and job_id == "certify-promotion":
                errors.extend(staging_qualification_assert_errors(job, job_id, "scripts/bot_promotion.py certify",
                              "staging-use-certify.jsonl", "staging-use-certify"))
                if (job.get("permissions") != {"contents": "read", "actions": "read"}
                        or set(job.get("needs") or []) != {"deploy", "voice-synthetic", "help-embed-synthetic",
                                                          "user-flow-synthetic", "pinned-history-guard"}
                        or job.get("if") != "success() && needs.deploy.outputs.promotion_clean == 'true' && vars.VOICE_SYNTHETIC_REQUIRED != 'false'"):
                    errors.append(f"{name}:{job_id}: must retain the success-only, complete qualification gate")
                continue  # offline certificate with a narrowly scoped readiness assertion
            else:
                # Retargeting a known CI job must not create an unapproved
                # deploy/probe route outside the deploy workflows.
                uses = job.get("uses")
                measured_staging = name == MEASUREMENT and measurement and job_id in MEASUREMENT_STAGING_JOBS
                text = measurement_deploy_scan_text(job_id, job) if measured_staging else str(job).lower()
                if (("environment" in job and not measured_staging)
                        or (uses is not None and REUSABLE_CALLS.get((name, job_id)) != uses)
                        or any(marker in text for marker in DEPLOY_MARKERS)):
                    errors.append(f"{name}:{job_id}: deployment/probe alternative outside approved deploy workflows")
    return errors


# Explicit inventory prevents deleting or retagging a container from shrinking
# the policy's scope. The deployment schema gate has a separate trixie pin.
BOOKWORM_JOBS = {
    "check.yml": ("check", "rust-tests", "coverage-shard", "ignored-db-stores",
                  "ignored-db-runtime", "fuzz-compile"),
    "reusable-rust-nextest.yml": ("nextest",),
    "pipeline-benchmark.yml": ("benchmark",),
}
BOOKWORM_IMAGE = ("rust:1.100-bookworm@sha256:"
                  "ade39a710ef85f3506cffcfec3e8a24ba090badef1dff2fb798f71d878833fea")
# (workflow, job, cache key prefix). The nightly sweep is split into four
# compiling jobs; the `sweep` aggregate compiles nothing and has no cache.
CACHE_JOBS = (("nightly.yml", "sweep-plan", "nightly-cargo"),
              ("nightly.yml", "sweep-partition", "nightly-cargo"),
              ("nightly.yml", "sweep-guarded", "nightly-cargo"),
              ("nightly.yml", "sweep-docs", "nightly-cargo"),
              ("pipeline-benchmark.yml", "benchmark", "pipeline-bench"))
CACHE_PATHS = "~/.cargo/registry\n~/.cargo/git\ntarget\n"


class ProductionStatusTests(unittest.TestCase):
    def setUp(self):
        with patch.object(sys, "path", [str(ROOT / "scripts"), *sys.path]):
            import production_ownership_status as status
        self.status = status
        self.fixture = json.loads((Path(__file__).parent / "fixtures/production_ownership_status_provider.json").read_text())

    def test_production_status_uses_current_detail_after_a_stale_application_list(self):
        provider = self.fixture["provider"]
        listing = provider["/containers/applications"][0]
        detail = provider[f"/containers/applications/{listing['id']}"]
        expected = detail["configuration"]["image"].split("@")[1]
        listing["configuration"]["image"] = listing["configuration"]["image"].replace("d" * 64, "e" * 64)
        client = Mock(api=provider.__getitem__)
        self.assertEqual(self.status.provider_sample(client, "c" * 32)["container"]["image_digest"], expected)
        detail["durable_objects"]["namespace_id"] = "f" * 32
        with self.assertRaisesRegex(self.status.GateError, "application_identity_drift"):
            self.status.provider_sample(client, "c" * 32)

    def test_recovery_projection_preserves_unfinished_rollout_status(self):
        status = self.status
        account = "c" * 32
        provider = self.fixture["provider"]
        rollouts = next(rows for key, rows in provider.items() if "/rollouts?" in key)
        client = Mock()
        client.api.side_effect = provider.__getitem__
        for phase in ("pending", "progressing"):
            with self.subTest(phase=phase):
                rollouts[0]["status"] = phase
                report = status.provider_sample(client, account, allow_rollout=True)
                self.assertEqual(report["container"]["rollout_status"], phase)
                with self.assertRaisesRegex(status.GateError, "latest_rollout_unbound"):
                    status.provider_sample(client, account)

    def test_wrong_dispatch_and_environment_refuse(self):
        status, fixture = self.status, self.fixture
        for case in fixture["dispatch_cases"]:
            env = fixture["github_environment"] | case.get("env", {})
            head = deepcopy(fixture["github_head"])
            head["object"]["sha"] = case.get("main_sha", head["object"]["sha"])
            refusal = self.assertRaisesRegex(status.GateError, case["refuse"]) if "refuse" in case else nullcontext()
            with self.subTest(case=case), refusal:
                status.verify_dispatch(env, case["event"], Mock(return_value=head))
        settings, branches = (fixture[key] for key in ("github_production_environment", "github_branches"))
        branches["branch_policies"][0].pop("type")
        status.environment_policy("true", Mock(side_effect=[settings, branches]))
        branches["branch_policies"][0]["type"] = "tag"
        with self.assertRaisesRegex(status.GateError, "production_environment_not_main_only"):
            status.environment_policy("true", Mock(side_effect=[settings, branches]))

    def test_bracket_and_fail_closed_projection(self):
        status, fixture = self.status, self.fixture
        account = "c" * 32
        env = {"PRODUCTION_WORKER_URL": status.PRODUCTION_URL,
               "OWNERSHIP_CONTROL_TOKEN": "t" * 32, "CLOUDFLARE_ACCOUNT_ID": account}
        deployments = f"/workers/scripts/{status.WORKER}/deployments"
        before = fixture["provider"]
        after = deepcopy(before)
        state = fixture["ownership"]
        client, read = Mock(), Mock(return_value=state)
        client.api.side_effect = lambda path: (after if read.called else before)[path]

        def observe():
            read.reset_mock()
            return status.read_status(env, client_factory=Mock(return_value=client), read=read)

        report = observe()
        self.assertEqual([call.args[0] for call in client.api.call_args_list], list(before) * 2)
        read.assert_called_once()
        self.assertEqual(report["ownership"], {"phase": "active", "epoch": 49, "running": True, "owner_actor": "redacted"})
        for private in ("private-marker", account):
            self.assertNotIn(private, json.dumps(report))
        with self.assertRaisesRegex(status.GateError, "worker_origin_mismatch"):
            status.read_status(env | {"PRODUCTION_WORKER_URL": "https://wrong.example"}, client_factory=self.fail)
        state["deploymentId"] = "wrong-worker"
        with self.assertRaisesRegex(status.GateError, "ownership_deployment_mismatch"):
            observe()
        state["deploymentId"] = state["owner"]["deploymentId"]
        after[deployments]["deployments"][0]["id"] = state["deploymentId"]
        with self.assertRaisesRegex(status.GateError, "provider_state_drift"):
            observe()
        before[deployments]["deployments"][0]["versions"] = None
        with self.assertRaisesRegex(status.GateError, "invalid_api_schema"):
            observe()
        read.assert_not_called()


class ProductionPromotionSkipTests(unittest.TestCase):
    SHA = "0123456789abcdef0123456789abcdef01234567"
    GUARD_REASONS = (
        "staging-not-green",
        "ci-pending", "live", "older-than-live", "held until 2999-01-01T00:00:00+00:00",
    )
    RECHECK_REASONS = (
        "live", "older-than-live", "operator-dispatch-active", "dispatch-check-unreadable",
        "held until 2999-01-01T00:00:00+00:00",
    )

    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location(
            "production_guard_acceptance", ROOT / "scripts/test-deploy-production.py")
        cls.producers = importlib.util.module_from_spec(spec)
        with patch.object(sys, "path", [str(ROOT / "scripts"), *sys.path]):
            spec.loader.exec_module(cls.producers)

    def setUp(self):
        self.workflow = load_workflows()["deploy-production.yml"]
        reporters = [(name, job) for name, job in self.workflow["jobs"].items()
                     if job.get("name", "").startswith("production promotion skipped (")]
        self.assertEqual(len(reporters), 1, "expose exactly one named production promotion skipped check")
        self.job_id, self.job = reporters[0]

    def context(self, guard_skip="", recheck_skip="", guard_result="success",
                recheck_result="skipped", attempt="3", target_sha=SHA, run_id="901",
                workflow_cancelled=False, guard_outputs=None, recheck_outputs=None):
        context = {
            "needs.guard.result": guard_result, "needs.recheck.result": recheck_result,
            # Keep expected identity independent of the job's output mappings.
            "expected.sha": target_sha, "workflow.cancelled": workflow_cancelled,
            "github.sha": "f" * 40, "github.run_id": run_id, "github.run_attempt": attempt,
            "github.repository": "TogetherWeOwn/two-bot-next",
        }
        producers = (
            ("guard", {"sha": target_sha, "skip": guard_skip} if guard_outputs is None else guard_outputs,
             ("sha", "skip")),
            ("recheck", {"skip": recheck_skip} if recheck_outputs is None else recheck_outputs, ("skip",)),
        )
        for name, emitted, keys in producers:
            job = self.workflow["jobs"][name]
            # The fixture represents outputs of the actual producer step,
            # never outputs injected straight into the dependent job.
            step_id = job["steps"][0]["id"]
            source = {**context, **{f"steps.{step_id}.outputs.{key}": value
                                   for key, value in emitted.items()}}
            for key in keys:
                self.assertIn(key, job["outputs"])
                context[f"needs.{name}.outputs.{key}"] = self.render(job["outputs"][key], source)
        return context

    def expression(self, text, context):
        text = text.strip().removeprefix("${{").removesuffix("}}").strip()
        booleans = {"true": "True", "false": "False"}
        text = re.sub(r"'[^']*'|\b(?:true|false)\b",
                      lambda match: booleans.get(match[0], match[0]), text)
        text = re.sub(r"\b(?:needs|github|steps|runner|inputs)\.[\w.-]+",
                      lambda match: repr(context.get(match[0], "")), text)
        statuses = {
            "always": True, "cancelled": context.get("workflow.cancelled", False),
            "success": context.get("status.success", True) and not context.get("workflow.cancelled", False),
            "failure": context.get("status.failure", False),
        }
        for name, result in statuses.items():
            text = re.sub(rf"\b{name}\s*\(\s*\)", repr(result), text)
        text = text.replace("&&", " and ").replace("||", " or ")
        text = re.sub(r"!(?!=)", " not ", text).strip()
        tree = ast.parse(text, mode="eval")
        allowed = (ast.Expression, ast.BoolOp, ast.And, ast.Or, ast.UnaryOp, ast.Not,
                   ast.Compare, ast.Eq, ast.NotEq, ast.Constant)
        self.assertTrue(all(isinstance(node, allowed) for node in ast.walk(tree)), text)
        return eval(compile(tree, "<workflow expression>", "eval"), {"__builtins__": {}})

    def render(self, text, context):
        return re.sub(r"\$\{\{(.*?)\}\}",
                      lambda match: str(self.expression(match[1], context)), str(text))

    def job_runs(self, context, *, job=None):
        job = self.job if job is None else job
        condition = job.get("if", "success()")
        # GitHub implicitly adds success() unless a status function overrides
        # it. Early deferrals have skipped dependencies, not successful ones.
        needs = job.get("needs", [])
        needs = [needs] if isinstance(needs, str) else needs
        results = [context.get(f"needs.{name}.result", "skipped") for name in needs]
        context = {**context, "status.success": all(result == "success" for result in results),
                   "status.failure": "failure" in results}
        if not re.search(r"\b(?:always|cancelled|success|failure)\s*\(", condition):
            if not context["status.success"] or context["workflow.cancelled"]:
                return False
        return bool(self.expression(condition, context))

    def upload_step(self):
        uploads = [step for step in self.job["steps"]
                   if step.get("uses", "").startswith("actions/upload-artifact@")]
        self.assertEqual(len(uploads), 1, "the skip receipt must be uploaded")
        return uploads[0]

    def report(self, context, reason):
        self.assertTrue(self.job_runs(context))
        self.assertEqual(self.render(self.job["name"], context), f"production promotion skipped ({reason})")
        outputs = self.job.get("outputs", {})
        self.assertIn("outcome", outputs)
        self.assertIn("reason", outputs)
        match = re.fullmatch(r"\$\{\{\s*steps\.([\w-]+)\.outputs\.outcome\s*\}\}", outputs["outcome"])
        self.assertIsNotNone(match, "outcome must forward the real reporting step output")
        report_id = match[1]
        reports = [step for step in self.job["steps"] if step.get("id") == report_id]
        self.assertEqual(len(reports), 1)
        step = reports[0]
        upload = self.upload_step()
        self.assertLess(self.job["steps"].index(step), self.job["steps"].index(upload),
                        "the reporting step must create the receipt before upload")
        self.assertTrue(self.expression(step.get("if", "success()"), context),
                        "the reporting step must execute for this skip reason")
        self.assertIn("run", step)
        self.assertNotIn("${{", step["run"], "workflow values must enter scripts through env")
        with tempfile.TemporaryDirectory(dir=os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR")) as tmp:
            root = Path(tmp)
            context = {**context, "runner.temp": str(root)}
            output, summary = root / "output", root / "summary"
            output.touch()
            summary.touch()
            env = {
                "PATH": os.environ["PATH"], "GITHUB_OUTPUT": str(output),
                "GITHUB_STEP_SUMMARY": str(summary), "GITHUB_RUN_ID": context["github.run_id"],
                "GITHUB_RUN_ATTEMPT": context["github.run_attempt"],
                "GITHUB_SHA": context["github.sha"], "GITHUB_REPOSITORY": context["github.repository"],
            }
            for bindings in (self.job.get("env", {}), step.get("env", {})):
                env.update({key: self.render(value, context) for key, value in bindings.items()})
            script = root / "report-script"
            script.write_text(step["run"])
            shell = step.get("shell", "bash --noprofile --norc -e -o pipefail {0}")
            command = [part.replace("{0}", str(script)) for part in shlex.split(shell)]
            result = subprocess.run(command, cwd=root, env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            emitted = dict(line.split("=", 1) for line in output.read_text().splitlines())
            context = {**context, **{f"steps.{report_id}.outputs.{key}": value
                                    for key, value in emitted.items()}}
            self.assertEqual(self.render(outputs["outcome"], context), "skipped")
            self.assertEqual(self.render(outputs["reason"], context), reason)
            self.assertRegex(result.stdout + result.stderr, r"::warning(?:\s[^\n]*?)?::")
            self.assertIn(reason, result.stdout + result.stderr)
            text = summary.read_text()
            self.assertIn(reason, text)
            self.assertIn(context["expected.sha"], text)
            self.assertIn("skip", text.lower())
            self.assertTrue(self.expression(upload.get("if", "true"), context))
            receipt_path = root / self.render(upload["with"]["path"], context)
            self.assertTrue(receipt_path.resolve().is_relative_to(root.resolve()))
            self.assertTrue(receipt_path.is_file(), "the required upload must point at the emitted JSON receipt")
            receipt = json.loads(receipt_path.read_text())
            self.assertEqual(receipt["outcome"], "skipped")
            self.assertEqual(receipt["reason"], reason)
            self.assertIn("sha", receipt)
            self.assertEqual(receipt["sha"], context["expected.sha"])
            self.assertEqual(str(receipt["run_id"]), context["github.run_id"])
            self.assertEqual(str(receipt["run_attempt"]), context["github.run_attempt"])
            artifact_name = self.render(upload["with"]["name"], context)
            self.assertEqual(artifact_name, "production-promotion-skipped-"
                             f"{context['github.run_id']}-{context['github.run_attempt']}")
            return artifact_name, receipt

    def test_release_plan_requires_the_validated_guard_output(self):
        jobs = self.workflow["jobs"]
        plan, guard = jobs["release-plan"], jobs["guard"]
        self.assertIn("guard", plan["needs"])
        self.assertEqual(guard["steps"][0]["id"], "guard")
        binding = guard["outputs"]["protected_release"]
        self.assertEqual(binding, "${{ steps.guard.outputs.protected_release }}")
        code, outputs, _, _, stdout = self.producers.GuardBehaviourTests().guard()
        self.assertEqual(code, 0, stdout)
        self.assertEqual(outputs["protected_release"], "false")
        context = {f"needs.{name}.result": "success" for name in plan["needs"]}
        context.update({"github.repository_id": "1396224242", "github.ref_protected": True,
                        "github.run_attempt": 1, "inputs.release_plan_run_id": "123", "workflow.cancelled": False})
        for emitted, expected in (({}, None), (outputs, None), ({**outputs, "protected_release": "true"}, "123")):
            with self.subTest(guard_output=emitted.get("protected_release")):
                step = {f"steps.guard.outputs.{key}": value for key, value in emitted.items()}
                context["needs.guard.outputs.skip"] = self.render(guard["outputs"]["skip"], step)
                context["needs.guard.outputs.protected_release"] = self.render(binding, step)
                actual = self.render(plan["env"]["RELEASE_PLAN_ID"], context) if self.job_runs(context, job=plan) else None
                self.assertEqual(actual, expected)

    def test_failed_recheck_retains_output_but_cannot_report_a_successful_skip(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get("PAPERCLIP_RUN_SCRATCH_DIR")) as tmp:
            output = Path(tmp) / "recheck-output"
            result = subprocess.run(
                [sys.executable, "-c", self.producers.RECHECK],
                env={"GITHUB_REPOSITORY": "TogetherWeOwn/two-bot-next", "SHA": self.SHA,
                     "HOLD_UNTIL": "2999-01-01T00:00:00Z", "GITHUB_OUTPUT": str(output),
                     # This is a directory: the real producer fails after writing its skip output.
                     "GITHUB_STEP_SUMMARY": tmp},
                capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("IsADirectoryError", result.stderr)
            emitted = dict(line.split("=", 1) for line in output.read_text().splitlines())
            self.assertEqual(emitted, {"skip": "held until 2999-01-01T00:00:00+00:00"})
            context = self.context(recheck_result="failure", recheck_outputs=emitted)
            self.assertEqual(context["needs.recheck.outputs.skip"], emitted["skip"])
            self.assertFalse(self.job_runs(context), "a failed recheck is not a successful skip")

    def test_workflow_cancellation_without_a_reason_is_not_a_skip(self):
        for cancelled in (False, True):
            for recheck in ("success", "skipped", "failure", "cancelled"):
                with self.subTest(workflow_cancelled=cancelled, recheck=recheck):
                    context = self.context(recheck_result=recheck, workflow_cancelled=cancelled)
                    self.assertFalse(self.job_runs(context))

    def test_workflow_cancellation_is_separate_from_reason_bearing_producers(self):
        for cancelled in (False, True):
            with self.subTest(workflow_cancelled=cancelled):
                self.assertTrue(self.job_runs(self.context(guard_skip="ci-pending",
                                                          workflow_cancelled=cancelled)))
                self.assertTrue(self.job_runs(self.context(recheck_skip="live", recheck_result="success",
                                                          workflow_cancelled=cancelled)))

    def test_receipt_identity_varies_with_target_and_run_id(self):
        for target, run_id, attempt, expected_name in (
            ("a" * 40, "2048", "12", "production-promotion-skipped-2048-12"),
            ("b" * 40, "99902", "8", "production-promotion-skipped-99902-8"),
        ):
            with self.subTest(target=target, run_id=run_id, attempt=attempt):
                name, receipt = self.report(self.context(guard_skip="ci-pending", target_sha=target,
                                                        run_id=run_id, attempt=attempt), "ci-pending")
                self.assertEqual(name, expected_name)
                self.assertEqual(receipt["sha"], target)
                self.assertEqual(str(receipt["run_id"]), run_id)
                self.assertEqual(str(receipt["run_attempt"]), attempt)

    def test_only_completed_main_staging_runs_notify_production(self):
        self.assertEqual(self.workflow["on"]["workflow_run"], {
            "workflows": ["deploy-staging"], "types": ["completed"], "branches": ["main"],
        })

    def test_early_skips_run_even_when_recheck_was_skipped(self):
        needs = self.job.get("needs", [])
        needs = [needs] if isinstance(needs, str) else needs
        self.assertTrue({"guard", "recheck"}.issubset(needs))
        for reason in self.GUARD_REASONS:
            with self.subTest(reason=reason):
                context = self.context(guard_skip=reason)
                self.assertTrue(self.job_runs(context))
                self.assertEqual(self.render(self.job["name"], context),
                                 f"production promotion skipped ({reason})")

    def test_late_skips_name_the_recheck_reason(self):
        for reason in self.RECHECK_REASONS:
            with self.subTest(reason=reason):
                context = self.context(recheck_skip=reason, recheck_result="success")
                self.assertTrue(self.job_runs(context))
                self.assertEqual(self.render(self.job["name"], context),
                                 f"production promotion skipped ({reason})")

    def test_failures_and_reasonless_runs_are_not_successful_skip_checks(self):
        for guard, recheck, early, late in (
            ("success", "success", "", ""), ("success", "skipped", "", ""),
            ("failure", "skipped", "ci-pending", ""),
            ("cancelled", "skipped", "ci-pending", ""), ("skipped", "skipped", "", ""),
            ("success", "failure", "", ""), ("success", "cancelled", "", ""),
            ("success", "failure", "", "held until 2999-01-01T00:00:00+00:00"),
            ("success", "cancelled", "", "held until 2999-01-01T00:00:00+00:00"),
        ):
            with self.subTest(guard=guard, recheck=recheck, early=early, late=late):
                self.assertFalse(self.job_runs(self.context(early, late, guard, recheck)))

    def test_reporter_has_no_environment_credentials_checkout_or_grants(self):
        self.assertEqual(self.job.get("permissions"), {})
        for field in ("environment", "secrets", "uses", "container", "services", "concurrency"):
            self.assertNotIn(field, self.job)
        self.assertTrue(runner_allowed(self.job_id, self.job["runs-on"]))
        self.assertNotIn("continue-on-error", self.job)
        serialized = json.dumps(self.job).lower()
        for credential in ("secrets.", "github.token", "github_token", "gh_token", "credentials:"):
            self.assertNotIn(credential, serialized)
        for step in self.job["steps"]:
            self.assertNotIn("continue-on-error", step)
            if "uses" in step:
                self.assertRegex(step["uses"], r"^actions/upload-artifact@[0-9a-f]{40}(?:\s|$)")
            else:
                self.assertIn("run", step)

    def test_reporting_cannot_gate_or_replace_real_deployment(self):
        self.assertEqual(production_errors(self.workflow), [])
        for name in ("guard", "schema-gate", "roles-gate", "soak", "recheck", "production"):
            needs = self.workflow["jobs"][name].get("needs", [])
            needs = [needs] if isinstance(needs, str) else needs
            self.assertNotIn(self.job_id, needs)

    def test_upload_is_required_and_distinguishes_run_attempts(self):
        upload = self.upload_step()
        self.assertEqual(upload["with"].get("if-no-files-found"), "error")
        self.assertNotIn("continue-on-error", upload)
        names = [self.render(upload["with"]["name"], self.context(attempt=attempt))
                 for attempt in ("3", "4")]
        self.assertNotEqual(*names)
        self.assertEqual(names, ["production-promotion-skipped-901-3", "production-promotion-skipped-901-4"])

    def test_guard_reasons_execute_the_reporter_and_upload_real_receipts(self):
        for reason in self.GUARD_REASONS:
            with self.subTest(reason=reason):
                self.report(self.context(guard_skip=reason), reason)

    def test_recheck_reasons_execute_the_reporter_and_upload_real_receipts(self):
        for reason in self.RECHECK_REASONS:
            with self.subTest(reason=reason):
                self.report(self.context(recheck_skip=reason, recheck_result="success"), reason)

    def test_rerun_receipt_uses_its_attempt_and_guarded_target_not_workflow_head(self):
        first = self.report(self.context(guard_skip="ci-pending", attempt="3"), "ci-pending")
        second = self.report(self.context(guard_skip="ci-pending", attempt="4"), "ci-pending")
        self.assertNotEqual(first[0], second[0])
        self.assertNotEqual(first[1]["run_attempt"], second[1]["run_attempt"])


class WorkflowTests(unittest.TestCase):
    def test_cargo_deny_keeps_transitive_unmaintained_advisories(self):
        config = tomllib.loads((ROOT / "deny.toml").read_text())
        self.assertEqual(config["advisories"]["unmaintained"], "all")

    def setUp(self):
        self.workflows = load_workflows()

    def test_release_sbom_readers_checkout_only_their_python_files(self):
        jobs = self.workflows["release.yml"]["jobs"]
        for job_id in ("sbom-target", "verify-sbom"):
            with self.subTest(job=job_id):
                checkout = jobs[job_id]["steps"][0]
                self.assertTrue(checkout["uses"].startswith("actions/checkout@"))
                self.assertEqual(checkout["with"], {
                    "persist-credentials": "false",
                    "sparse-checkout": "/scripts/release-sbom-target.py\n/scripts/script_intake.py\n",
                    "sparse-checkout-cone-mode": "false",
                })

    def assert_bookworm_image(self, workflows, workflow, job):
        actual = workflows[workflow]["jobs"].get(job, {}).get("container", {})
        self.assertIsInstance(actual, dict, f"{workflow}:{job} requires a container")
        self.assertEqual(actual.get("image"), BOOKWORM_IMAGE, f"{workflow}:{job}")

    def assert_compiler_cache(self, workflows, workflow, job, prefix):
        steps = workflows[workflow]["jobs"][job]["steps"]
        caches = [step for step in steps
                  if str(step.get("uses", "")).startswith("actions/cache/restore@")]
        self.assertEqual(len(caches), 1, f"{workflow}:{job} needs one primary cache")
        options = caches[0]["with"]
        self.assertEqual(options.get("key"),
                         "${{ runner.os }}-" + prefix +
                         "-${{ hashFiles('Cargo.lock', 'rust-toolchain.toml') }}")
        self.assertEqual(options.get("path"), CACHE_PATHS)
        self.assertEqual(options.get("restore-keys"),
                         "${{ runner.os }}-" + prefix + "-\n")

    def test_bookworm_image_policy_inventory_is_complete(self):
        # Deliberately independent of the inventory used by both the real-tree
        # check and its mutants: deleting scope must not delete its oracle.
        self.assertEqual(BOOKWORM_JOBS, {
            "check.yml": ("check", "rust-tests", "coverage-shard", "ignored-db-stores",
                          "ignored-db-runtime",
                          "fuzz-compile",),
            "reusable-rust-nextest.yml": ("nextest",),
            "pipeline-benchmark.yml": ("benchmark",),
        })

    def test_compiler_cache_policy_inventory_is_complete(self):
        self.assertEqual(CACHE_JOBS, (
            ("nightly.yml", "sweep-plan", "nightly-cargo"),
            ("nightly.yml", "sweep-partition", "nightly-cargo"),
            ("nightly.yml", "sweep-guarded", "nightly-cargo"),
            ("nightly.yml", "sweep-docs", "nightly-cargo"),
            ("pipeline-benchmark.yml", "benchmark", "pipeline-bench"),
        ))

    def assert_loopback_forward_is_pinned(self, run):
        self.assertIn("set -e", run)
        hosts_tmp = run.index('hosts_tmp="${RUNNER_TEMP:?RUNNER_TEMP must be set}/hosts"')
        resolve = run.index("getent ahostsv4 agent-testdb")
        remove_stale_pin = run.index("sed -E 's/(^|[[:space:]])agent-testdb([[:space:]]|$)/ /g' /etc/hosts > \"$hosts_tmp\"")
        self.assertNotIn("sed -i -E", run)
        self.assertLess(hosts_tmp, remove_stale_pin)
        copy_hosts = run.index('cat "$hosts_tmp" > /etc/hosts')
        cleanup_hosts = run.index('rm -f "$hosts_tmp"')
        self.assertLess(remove_stale_pin, copy_hosts)
        self.assertLess(copy_hosts, cleanup_hosts)
        pin = run.index("printf '%s agent-testdb\\n' \"$service_ip\" >> /etc/hosts")
        verify_pin = run.index('getent ahostsv4 agent-testdb | awk \'NR == 1 { print $1; exit }\'')
        forward = run.index("TCP:agent-testdb:5432")
        ready = run.index("pg_isready -q -h 127.0.0.1")
        self.assertIn("for attempt in $(seq 1 30)", run[:resolve])
        self.assertLess(remove_stale_pin, resolve)
        self.assertLess(resolve, pin)
        self.assertLess(pin, verify_pin)
        mismatch_check = run.index('if [ "$pinned_ip" != "$service_ip" ]; then')
        mismatch_exit = run.index("exit 1", mismatch_check)
        self.assertLess(verify_pin, mismatch_check)
        self.assertLess(mismatch_exit, forward)
        self.assertLess(verify_pin, forward)
        self.assertLess(forward, ready)
        self.assertIn("sleep 1", run)
        fail_closed = run.index('if [ -z "$service_ip" ]; then')
        self.assertLess(fail_closed, pin)
        self.assertLess(run.index("exit 1", fail_closed), pin)
        self.assertIn("[[ \"$service_ip\" =~ ^([0-9]{1,3}\\.){3}[0-9]{1,3}$ ]]", run)
        # A failed lookup must empty the result, not kill the step under pipefail.
        self.assertIn('service_ip="$(getent ahostsv4 agent-testdb 2>/dev/null | awk \'NR == 1 { print $1; exit }\')" || service_ip=""', run)
        self.assertIn('echo "agent-testdb did not resolve to an IPv4 address"', run)

    def assert_wal_reload_ordering_is_pinned(self, run, max_wal="512MB", min_wal="64MB"):
        # Order is load-bearing both ways: the ALTERs must precede the
        # reload (ALTER SYSTEM only writes postgresql.auto.conf, which the
        # reload reads), and the reload must precede the first createdb,
        # since the bootstrap databases are created later in this same step.
        reload = run.index("pg_reload_conf()")
        self.assertLess(
            run.index(f"ALTER SYSTEM SET max_wal_size = '{max_wal}'"),
            reload,
            "max_wal_size ALTER must precede pg_reload_conf()",
        )
        self.assertLess(
            run.index(f"ALTER SYSTEM SET min_wal_size = '{min_wal}'"),
            reload,
            "min_wal_size ALTER must precede pg_reload_conf()",
        )
        self.assertLess(
            reload,
            run.index("createdb "),
            "pg_reload_conf() must precede the first createdb",
        )

    def test_ignored_test_names_include_intervening_comments_and_blank_lines(self):
        separators = (
            "",
            "\n \t\n",
            "// first comment\n\n  // second comment\n",
            "/* block comment\n   on two lines */\n",
            "/* inline comment */ ",
            "#[tokio::test]\n\n// between attribute and function\n",
            "// before attribute\n#[tokio::test]\n/* after attribute */\n\n",
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "crates/fixture/tests/discovery.rs"
            source.parent.mkdir(parents=True)
            for separator in separators:
                for prefix in ("", "async "):
                    with self.subTest(separator=separator, prefix=prefix):
                        source.write_text(
                            '#[test]\nfn ordinary_before() {}\n'
                            '#[ignore = "requires disposable test database"]\n'
                            + separator + prefix + 'fn selected() {}\n'
                            '#[test]\nfn ordinary_after() {}\n'
                            '#[ignore]\nfn other_ignored() {}\n'
                            'struct NotAFunction;\nfn unrelated() {}\n',
                            encoding="utf-8",
                        )
                        with patch(f"{__name__}.ROOT", root):
                            self.assertEqual(
                                ignored_test_names("discovery"), ["selected", "other_ignored"],
                            )

    def test_ignored_test_names_fail_closed_on_unsupported_forms(self):
        unsupported = (
            ("public function", '#[ignore]\npub async fn omitted() {}\n'),
            ("multiline attribute", '#[ignore]\n#[cfg_attr(\n'
             '    all(feature = "first", feature = "second"),\n'
             '    tokio::test\n)]\nasync fn omitted() {}\n'),
            ("nested block comment", '#[ignore]\n/* outer comment\n'
             '   /* nested comment */\n*/\nasync fn omitted() {}\n'),
            ("non-function item", '#[ignore]\nstruct NotAFunction;\nfn unrelated() {}\n'),
            ("no following function", '#[ignore]\n'),
            ("no final newline", '#[ignore]'),
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "crates/fixture/tests/discovery.rs"
            source.parent.mkdir(parents=True)
            for label, declaration in unsupported:
                with self.subTest(form=label):
                    source.write_text(
                        '#[ignore]\nfn discovered() {}\n' + declaration,
                        encoding="utf-8",
                    )
                    with patch(f"{__name__}.ROOT", root):
                        with self.assertRaisesRegex(
                            ValueError, r"discovery\.rs: discovered 1 of 2 ignored test functions",
                        ):
                            ignored_test_names("discovery")

    def test_backfill_quarantine_tripwire_reports_growth_shrinkage_and_untracked(self):
        pinned = {"alpha": "TOG-1", "beta": "TOG-2"}
        clean = {
            "alpha": '#[ignore = "quarantined red, tracked by TOG-1"]',
            "beta": '#[ignore = "quarantined red, tracked by TOG-2"]',
        }
        self.assertEqual(backfill_quarantine_errors(pinned, clean), [])
        grown = dict(clean, gamma='#[ignore = "quarantined red, tracked by TOG-3"]')
        [growth] = backfill_quarantine_errors(pinned, grown)
        self.assertIn("gamma", growth)
        self.assertIn("grew", growth)
        [shrinkage] = backfill_quarantine_errors(
            pinned, {"alpha": clean["alpha"]},
        )
        self.assertIn("shrank", shrinkage)
        self.assertIn("BACKFILL_QUARANTINE", shrinkage)
        self.assertIn("beta", shrinkage)
        untracked = dict(clean, alpha='#[ignore = "quarantined red, requires authorized TEST_DATABASE_URL"]')
        [missing] = backfill_quarantine_errors(pinned, untracked)
        self.assertIn("alpha", missing)
        self.assertIn("TOG-1", missing)

    def test_fixed_backfill_test_can_keep_database_ignore_after_quarantine_ratchet(self):
        reason = '#[ignore = "requires authorized TEST_DATABASE_URL"]'
        [shrinkage] = backfill_quarantine_errors({"alpha": "TOG-1"}, {"alpha": reason})
        self.assertIn("shrank", shrinkage)
        self.assertIn("alpha", shrinkage)
        self.assertEqual(backfill_quarantine_errors({}, {"alpha": reason}), [])

    def _assert_backfill_quarantine_skip_sites(self, current):
        # All three skip sites pin every quarantined test: the coverage sweep
        # and the store lane (check.yml) plus the nightly sweep (nightly.yml).
        check_jobs = self.workflows["check.yml"]["jobs"]
        coverage_step = next(
            step for step in check_jobs["coverage-shard"]["steps"]
            if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
        )
        [coverage_sweep] = [
            line for line in shell_logical_lines(coverage_step["run"])
            if line.startswith("test_run ") and "--workspace --lib --bins --tests" in line
            and "-- --ignored" in line
        ]
        coverage_skips = set(re.findall(r"--skip (\S+)", coverage_sweep))
        [store_lane] = [
            line
            for job in check_jobs.values() for candidate in job.get("steps", [])
            for line in shell_logical_lines(str(candidate.get("run", "")))
            if "--test backfill_audit_log" in line
        ]
        store_skips = set(re.findall(r"--skip (\S+)", store_lane))
        [nightly_sweep] = [
            line
            for candidate in self.workflows["nightly.yml"]["jobs"]["sweep-plan"]["steps"]
            if candidate.get("name") == "Full workspace sweep including ignored tests"
            for line in shell_logical_lines(str(candidate.get("run", "")))
        ]
        nightly_skips = set(re.findall(r"--skip (\S+)", nightly_sweep))
        self.assertEqual(
            store_skips, set(BACKFILL_QUARANTINE),
            "store skip set must match quarantine; un-skip graduated tests in the fail-closed lane",
        )
        graduated = set(current) - set(backfill_quarantine_members(current))
        blocked = {}
        for name in sorted(graduated):
            # These backfill fns are top-level: unrelated module-only filters
            # such as channel_moderation_store:: cannot block their bare paths.
            matches = sorted(
                skip for skip in nightly_skips
                if skip.rsplit("::", 1)[-1] and skip_blocks_test(skip, name)
            )
            if matches:
                blocked[name] = matches
        self.assertEqual(blocked, {}, "un-skip graduated backfill tests in the nightly sweep")
        for name in sorted(BACKFILL_QUARANTINE):
            with self.subTest(quarantined=name):
                self.assertIn(name, coverage_skips)
                self.assertIn(name, store_skips)
                self.assertIn(name, nightly_skips)

    def test_voice_synthetic_shape_is_pinned_and_mutations_fail(self):
        import copy
        synthetic = self.workflows["voice-synthetic.yml"]
        self.assertEqual(voice_synthetic_errors(synthetic), [])
        for mutate in (
            lambda w: w["jobs"]["synthetic"].pop("if"),
            lambda w: w["jobs"]["synthetic"].__setitem__("environment", "staging"),
            lambda w: w["on"].__setitem__("push", None),
            lambda w: w["jobs"]["synthetic"]["steps"][-2].__setitem__("run", "wrangler deploy"),
            lambda w: w["jobs"]["synthetic"]["steps"][-2].update(
                run=w["jobs"]["synthetic"]["steps"][-2]["run"].replace(" --room-naming", "")),
            lambda w: w["jobs"]["staging-window"]["steps"][-1].update(run="true"),
            lambda w: w["jobs"]["synthetic"]["steps"][0].__setitem__("env", {"T": "${{ secrets.TWO_VOICE_SYNTHETIC_BOT_TOKEN }}"}),
            lambda w: w["jobs"]["synthetic"]["steps"][1]["with"].pop("sparse-checkout"),
            lambda w: w["jobs"]["synthetic"]["steps"][1]["with"].update({
                "sparse-checkout": "/scripts/staging_voice_synthetic.py\n"}),
            lambda w: w["jobs"]["synthetic"]["steps"][1]["with"].pop("sparse-checkout-cone-mode"),
            lambda w: w["on"]["workflow_call"]["inputs"].pop("artifact_invocation"),
            lambda w: w["on"]["workflow_call"]["inputs"]["artifact_invocation"].update({"required": "true"}),
            lambda w: w["jobs"]["staging-window"]["steps"][4]["with"].update({"name": "collision"}),
            lambda w: w["jobs"]["synthetic"]["steps"][-1]["with"].update({"name": "collision"}),
        ):
            changed = copy.deepcopy(synthetic)
            mutate(changed)
            self.assertNotEqual(voice_synthetic_errors(changed), [])

    def test_voice_prepared_profile_rejects_mutations(self):
        import copy
        workflow = self.workflows["voice-synthetic.yml"]
        mutations = (
            (lambda w: w["on"]["workflow_call"]["inputs"]["deploy_staging_call"].update({"default": "true"}), "call-mode profile"),
            (lambda w: w["jobs"]["staging-window"].update({"if": "github.ref == 'refs/heads/main'"}), "attempt guard"),
            (lambda w: w["jobs"]["synthetic"].update({"if": "github.ref == 'refs/heads/main'"}), "synthetic: must run"),
            (lambda w: w["jobs"]["rerun-refusal"].update({"environment": "staging"}), "terminal failure sentinel"),
            (lambda w: w["jobs"]["rerun-refusal"]["steps"][0].update({"run": "exit 0"}), "terminal failure sentinel"),
            (lambda w: w["jobs"]["rerun-refusal"]["needs"].remove("synthetic"), "terminal failure sentinel"),
            (lambda w: w["jobs"]["synthetic"]["steps"][0].update({"env": {"TOKEN": "${{ secrets.TWO_VOICE_SYNTHETIC_BOT_TOKEN }}"}}), "only the Run step may hold a secret"),
            (lambda w: w["jobs"]["synthetic"]["steps"][0].update({"continue-on-error": "true"}), "before checkout"),
            (lambda w: w["jobs"]["synthetic"]["steps"][0].update({"run": 'echo /tmp >> "$GITHUB_PATH"'}), "Actions command files"),
            (lambda w: w["jobs"]["synthetic"]["steps"][1].update({"if": "always()"}), "wait for the budget check"),
            (lambda w: w["jobs"]["synthetic"]["steps"][-2].update({"run": "wrangler deploy"}), "reviewed script"),
        )
        for mutate, diagnostic in mutations:
            changed = copy.deepcopy(workflow)
            mutate(changed)
            errors = voice_synthetic_errors(changed)
            self.assertTrue(any(diagnostic in error for error in errors), errors)

    def test_voice_staging_window_checkout_rejects_input_drift(self):
        workflow = self.workflows["voice-synthetic.yml"]
        self.assertEqual(voice_synthetic_errors(workflow), [])
        checkout = workflow["jobs"]["staging-window"]["steps"][0]
        inputs = checkout["with"]
        paths = inputs["sparse-checkout"].splitlines(keepends=True)
        mutations = {
            "full checkout": {key: inputs[key] for key in ("persist-credentials", "fetch-depth")},
            "wider checkout": {**inputs, "sparse-checkout": "/wrangler/scripts/\n"},
            "cone mode": {**inputs, "sparse-checkout-cone-mode": "true"},
            "ref override": {**inputs, "ref": "main"},
            "filter override": {**inputs, "filter": "blob:none"},
            **{f"missing {path.strip()}": {**inputs, "sparse-checkout": "".join(p for p in paths if p != path)}
               for path in paths},
        }
        for label, changed_inputs in mutations.items():
            with self.subTest(label=label):
                changed = deepcopy(workflow)
                changed["jobs"]["staging-window"]["steps"][0]["with"] = changed_inputs
                self.assertEqual(voice_synthetic_errors(changed), [
                    "voice-synthetic.yml:staging-window: checkout must match the pinned action and exact inputs",
                ])

    def test_staging_voice_move_sparse_checkout_loads_entry_points(self):
        steps = self.workflows["staging-voice-move.yml"]["jobs"]["verify-lease"]["steps"]
        paths = steps[0]["with"]["sparse-checkout"].splitlines()
        entries = {shlex.split(step["run"])[1] for step in steps if step.get("run", "").startswith("node ")}
        self.assertTrue(entries)
        # Import each entry from just the checkout's files. Importing the
        # modules bypasses their direct-invocation lease commands.
        load = """
globalThis.fetch = () => { throw new Error("Unexpected fetch during voice lease import"); };
for (const entry of process.argv.slice(2)) await import("./" + entry);
"""
        with tempfile.TemporaryDirectory(prefix="staging-voice-move-checkout-") as directory:
            for pattern in paths:
                self.assertRegex(pattern, r"\A/(?:[A-Za-z0-9_-]+/)*[A-Za-z0-9_-]+\.(?:mjs|ts|json)\Z")
                path = pattern[1:]
                target = Path(directory) / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes((ROOT / path).read_bytes())
            result = subprocess.run(["node", "--input-type=module", "-e", load, "sparse-checkout-probe", *sorted(entries)],
                                    cwd=directory, env={"PATH": os.environ["PATH"]},
                                    capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_staging_automod_dispatch_runs_from_sparse_checkout(self):
        steps = self.workflows["staging-automod-preview.yml"]["jobs"]["dry-run"]["steps"]
        deny_fetch = "--import=data:text/javascript,globalThis.fetch=()=>process.exit(70)"
        probe = """
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
const [node, entry, ...args] = process.argv.slice(1);
const { bindStagingAutomodDispatch } = await import("./" + entry);
for (const optIn of ["false", "true"]) {
  const env = { ...process.env, STAGING_AUTOMOD_REHEARSAL: optIn,
    ACTIONS_ID_TOKEN_REQUEST_URL: "https://pipelines.actions.githubusercontent.com/token",
    ACTIONS_ID_TOKEN_REQUEST_TOKEN: "synthetic-oidc-request", OWNERSHIP_CONTROL_TOKEN: "synthetic".repeat(5) };
  assert.equal(await bindStagingAutomodDispatch(env), undefined);
  const { status, stdout, stderr } = spawnSync(node, [entry, ...args], { env, encoding: "utf8", timeout: 5_000 });
  assert.deepEqual([status, stdout, stderr], optIn === "true" ? [1, "", "staging_automod_rehearsal_failed\\n"] : [0, "", ""]);
}
"""
        with tempfile.TemporaryDirectory(prefix="staging-automod-checkout-") as directory:
            for pattern in steps[0]["with"]["sparse-checkout"].splitlines():
                self.assertRegex(pattern, r"\A/(?:[A-Za-z0-9_-]+/)*[A-Za-z0-9_.-]+\.(?:mjs|ts|json)\Z")
                target = Path(directory) / pattern[1:]
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes((ROOT / pattern[1:]).read_bytes())
            result = subprocess.run(["node", "--input-type=module", "-e", probe, *shlex.split(steps[-1]["run"])],
                                    cwd=directory, env={"PATH": os.environ["PATH"], "NODE_OPTIONS": deny_fetch},
                                    capture_output=True, text=True, timeout=15)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_voice_refuses_before_checkout_and_rechecks_after_setup(self):
        steps = self.workflows["voice-synthetic.yml"]["jobs"]["synthetic"]["steps"]
        self.assertEqual(steps[0].get("id"), "budget")
        self.assertTrue(steps[1]["uses"].startswith("actions/checkout@"))
        self.assertEqual(steps[2].get("id"), "voice")
        budget, _, voice, _ = steps

        def run(step, now, grant, *, anchor=1000, required="", token="fixture"):
            env = {"VOICE_JOB_ANCHOR": str(anchor), "GRANT_EXPIRES_AT": str(grant),
                   "VOICE_WORK_SECONDS": voice["env"]["VOICE_WORK_SECONDS"],
                   "VOICE_SYNTHETIC_REQUIRED": required, "GITHUB_OUTPUT": "/dev/stdout",
                   "RUN_ID": "1", "NOW": str(now), "PATH": "/nonexistent"}
            if step is voice and token:
                env["TWO_VOICE_SYNTHETIC_BOT_TOKEN"] = token
            fake = ('date() { printf "%s\n" "$NOW"; }; '
                    'timeout() { printf "%s\n" "voice invoked" "$@"; };\n')
            return subprocess.run(["/bin/bash", "-c", fake + step["run"]], env=env,
                                  capture_output=True, text=True, timeout=5, check=False)

        # A runner assigned five minutes after the predecessor still gets its
        # own budget, provided the original grant has room for the attempt.
        admitted = run(budget, 1300, 4000000, anchor=1000)
        self.assertEqual(admitted.returncode, 0, admitted.stdout)
        self.assertEqual(admitted.stdout, "started_at=1300\n")
        started = admitted.stdout.strip().removeprefix("started_at=")
        exercised = run(voice, 1304, 4000000, anchor=started)
        self.assertEqual(exercised.returncode, 0, exercised.stdout)
        self.assertEqual(exercised.stdout.splitlines(), [
            "voice invoked", "-s", "KILL", "630s", "python3", "scripts/staging_voice_synthetic.py",
            "--room-naming", "--evidence", "voice-synthetic-1-1.json", "exercised=true",
        ])
        self.assertEqual(run(budget, 1300, 1932000, anchor=1000).returncode, 1)

        # Actions' default success guard skips checkout and Run on refusal.
        for grant in (1000000, 1632000, "4e6"):
            with self.subTest(grant=grant):
                refused = run(budget, 1000, grant)
                self.assertEqual(refused.returncode, 1, refused.stderr)
                self.assertIn("::error::not enough runner or staging grant time", refused.stdout)
                self.assertNotIn("voice invoked", refused.stdout)
                self.assertNotIn("exercised=true", refused.stdout)

        # Checkout can consume the remaining margin. Early admission conveys
        # no authority to the Run step, which checks the original grant again.
        self.assertEqual(run(budget, 1000, 1633000).returncode, 0)
        for now, anchor, grant in ((1001, 1000, 1633000), (1388, 1300, 4000000),
                                   (1000, 1001, 4000000), (1000, "", 4000000)):
            with self.subTest(now=now, anchor=anchor, grant=grant):
                refused = run(voice, now, grant, anchor=anchor)
                self.assertEqual(refused.returncode, 1, refused.stderr)
                self.assertIn("::error::not enough runner or staging grant time", refused.stdout)
                self.assertNotIn("voice invoked", refused.stdout)
                self.assertNotIn("exercised=true", refused.stdout)
        self.assertEqual(run(budget, 1135, 4000000, required="false").returncode, 0)
        optional = run(voice, 1135, 4000000, required="false", token="")
        self.assertEqual(optional.returncode, 0, optional.stderr)
        self.assertIn("::notice::voice synthetic not configured", optional.stdout)
        self.assertNotIn("exercised=true", optional.stdout)

    def test_voice_workflow_refuses_attempts_without_cleanup_time(self):
        voice = self.workflows["voice-synthetic.yml"]["jobs"]["synthetic"]["steps"][-2]
        fake = ('date() { printf "%s\n" "$tick"; }; '
                'timeout() { printf "%s\n" "$3"; tick=$((tick+8)); return "$STATUS"; }; '
                'sleep() { printf "pause\n"; tick=$((tick+$1)); };\n')
        for grant, anchor, now, status, count in ((999000, 990, 1000, 0, 0), (1631000, 990, 1000, 0, 0),
                                                  (1699000, 990, 1000, 1, 1), (4000000, 975, 1000, 1, 1),
                                                  (4000000, 990, 1000, 0, 1), (4000000, 990, 1215, 0, 0),
                                                  (4000000, "", 1000, 0, 0)):
            with self.subTest(grant=grant, anchor=anchor, now=now, status=status):
                result = subprocess.run(["bash", "-c", f"tick={now}; " + fake + voice["run"]],
                                        capture_output=True, text=True, check=False,
                                        env={"TWO_VOICE_SYNTHETIC_BOT_TOKEN": "fixture", "GRANT_EXPIRES_AT": str(grant),
                                             "VOICE_JOB_ANCHOR": str(anchor),
                                             "VOICE_WORK_SECONDS": voice["env"]["VOICE_WORK_SECONDS"],
                                             "STATUS": str(status), "RUN_ID": "1", "GITHUB_OUTPUT": "/dev/stdout"})
                self.assertEqual(result.returncode, status or int(not count), result.stderr)
                self.assertEqual(result.stdout.splitlines().count("630s"), count)
                self.assertEqual("exercised=true" in result.stdout.splitlines(), bool(count and not status))
                self.assertNotIn("pause", result.stdout)

    def test_soak_checkout_import_does_not_allow_error_rate_gate_execution(self):
        self.assertEqual(staging_error_rate_gate_errors(self.workflows), [])
        diagnostic = (f"{STAGING_SOAK}: error-rate gate marker {ERROR_RATE_GATE_SCRIPT} "
                      "outside deploy-staging/deploy-production")
        for job in ("begin", "finish"):
            with self.subTest(job=job):
                changed = deepcopy(self.workflows)
                steps = changed[STAGING_SOAK]["jobs"][job]["steps"]
                steps.append({"run": f"node wrangler/scripts/{ERROR_RATE_GATE_SCRIPT}"})
                self.assertIn(diagnostic, staging_error_rate_gate_errors(changed))

        changed = deepcopy(self.workflows)
        checkout = changed[STAGING_SOAK]["jobs"]["begin"]["steps"][1]["with"]
        checkout["sparse-checkout"] += f"/wrangler/scripts/{ERROR_RATE_GATE_SCRIPT}\n"
        self.assertIn(diagnostic, staging_error_rate_gate_errors(changed))

    def test_production_watch_binds_the_cut_and_admitted_build(self):
        jobs = self.workflows["deploy-production.yml"]["jobs"]
        steps = jobs["production"]["steps"]
        indices = {step["id"]: index for index, step in enumerate(steps) if "id" in step}
        protected_takeover = next(index for index, step in enumerate(steps)
                                  if step.get("name") == "Take over only the Worker produced by this protected upload")
        cut = steps[indices["watch_cut"]]
        self.assertIn("cut_start=%s", cut["run"])
        self.assertLess(indices["watch_cut"], min(indices["takeover"], protected_takeover))
        self.assertLess(indices["promotion_recheck"], indices["watch"])
        watch = steps[indices["watch"]]
        self.assertEqual(watch["env"]["CUT_START"], "${{ steps.watch_cut.outputs.cut_start }}")
        self.assertIn('["receipt"]["build"]["deploy_id"]', watch["run"])
        self.assertIn('--deploy-id "$build_deploy_id"', watch["run"])
        self.assertIn('--cut-start "$CUT_START"', watch["run"])
        self.assertIn("steps.watch.outputs.verdict == 'breach'", steps[indices["watch_rollback"]]["if"])
        self.assertIn("needs.production.result != 'success'", jobs["release-recover"]["if"])

    def test_production_fault_inputs_absent_and_recovery_chain_stays_red(self):
        text = (ROOT / ".github/workflows/deploy-production.yml").read_text()
        self.assertNotIn("inject_error_rate_spike", text.lower())
        self.assertNotIn("inject_gateway_failure", text.lower())
        self.assertNotIn("--rehearsal-firing", text)
        original = self.workflows["deploy-production.yml"]
        self.assertEqual(production_error_rate_gate_errors(original), [])

        def step(workflow, name):
            return next(s for s in workflow["jobs"]["production"]["steps"] if s.get("id") == name)

        for label, change in {
            "snapshot after deploy": lambda w: w["jobs"]["production"]["steps"].remove(step(w, "snapshot")),
            "recovery without failure": lambda w: step(w, "auto_rollback").update({"if": "always()"}),
            "recovery without snapshot": lambda w: step(w, "auto_rollback").update({"run": "echo recovered"}),
            "worker-only restore": lambda w: step(w, "auto_rollback").update({"run": "wrangler rollback"}),
            "gate tolerates failure": lambda w: step(w, "gate").update({"continue-on-error": True}),
            "error gate tolerates failure": lambda w: step(w, "error_rate_gate").update({"continue-on-error": True}),
            "job tolerates failure": lambda w: w["jobs"]["production"].update({"continue-on-error": True}),
            "dispatch recovery": lambda w: step(w, "auto_rollback").update({"run": "gh workflow run deploy-production.yml"}),
        }.items():
            changed = deepcopy(original)
            change(changed)
            with self.subTest(label=label):
                self.assertTrue(production_error_rate_gate_errors(changed))

    def test_predecessor_checkout_keeps_history_and_limits_worktree(self):
        name = "build-predecessor.yml"
        rejection = f"{name}: expected the pinned protected workflow"
        self.assertNotIn(rejection, workflow_policy_errors(self.workflows))
        steps = self.workflows[name]["jobs"]["build"]["steps"]
        checkout = steps[0]["with"]
        self.assertEqual(checkout["fetch-depth"], "0")
        self.assertNotIn("filter", checkout)
        self.assertNotIn("sparse-checkout", checkout)
        prepare = next(step for step in steps if step.get("name") ==
                       "Verify the protected input and export the reviewed tree")
        self.assertEqual(prepare["run"].splitlines()[-2:], [
            "git sparse-checkout set --cone scripts",
            "python3 scripts/build_predecessor.py prepare",
        ])

    def test_scheduled_staging_observer_cannot_replace_pending_lifecycle_holders(self):
        workflow = self.workflows["synthetic-user-flow.yml"]
        self.assertEqual(workflow["jobs"]["staging"]["concurrency"],
                         {"group": "synthetic-user-flow-staging", "cancel-in-progress": "false"})
        self.assertNotIn("concurrency", workflow)
        self.assertEqual(synthetic_user_flow_errors(workflow), [])
        # GitHub group matching is case-insensitive, and expressions can alias
        # the holder too. Only the fixed independent observer queue is accepted.
        for group in ("staging-lifecycle", "STAGING-LIFECYCLE", "deploy-staging",
                      "DEPLOY-STAGING", "synthetic-user-flow-production",
                      "${{ 'staging-lifecycle' }}"):
            for level in ("workflow", "job"):
                changed = deepcopy(workflow)
                target = changed if level == "workflow" else changed["jobs"]["staging"]
                target["concurrency"] = {"group": group, "cancel-in-progress": "false"}
                with self.subTest(group=group, level=level):
                    self.assertTrue(synthetic_user_flow_errors(changed))
        # Queue independence must not grant the observer lifecycle authority
        # or turn refusal/unknown stop into an idle success.
        for command in ("begin", "consume", "rebind", "finish", "acquire", "release"):
            changed = deepcopy(workflow)
            changed["jobs"]["staging"]["steps"][2]["run"] = (
                "node wrangler/scripts/staging-use-pipeline.mjs " + command)
            with self.subTest(command=command):
                self.assertTrue(synthetic_user_flow_errors(changed))
        for key, value in (("continue-on-error", "true"), ("if", "false")):
            changed = deepcopy(workflow)
            changed["jobs"]["staging"]["steps"][2][key] = value
            with self.subTest(key=key):
                self.assertTrue(synthetic_user_flow_errors(changed))

    def test_production_synthetic_has_no_shared_staging_queue(self):
        workflow = self.workflows["synthetic-user-flow.yml"]
        self.assertEqual(synthetic_user_flow_errors(workflow), [])
        for group in ("synthetic-user-flow", "staging-lifecycle"):
            changed = deepcopy(workflow)
            changed["concurrency"] = {"group": group, "cancel-in-progress": "false"}
            self.assertTrue(synthetic_user_flow_errors(changed))
        changed = deepcopy(workflow)
        changed["jobs"]["prod-passive"]["concurrency"]["group"] = "staging-lifecycle"
        self.assertTrue(synthetic_user_flow_errors(changed))

    def test_music_deploy_is_exact_sha_staging_first_and_environment_split(self):
        name = "deploy-music-production.yml"
        workflow, jobs = self.workflows[name], self.workflows[name]["jobs"]
        self.assertEqual(list(workflow["on"]), ["workflow_dispatch"])
        self.assertEqual(workflow["on"]["workflow_dispatch"]["inputs"]["action"]["options"],
                         ["staging", "production", "drain", "catalogue-staging", "catalogue-production"])
        self.assertEqual(workflow["permissions"], {})
        self.assertEqual(workflow["concurrency"]["group"], DISJOINT_PRE_REAPER_EXPRESSIONS[(name, None)])
        # The raw input is read only by the run title and the guard; jobs use its verified output.
        self.assertEqual(str(workflow).count("inputs.sha"), 2)
        self.assertEqual(jobs["guard"]["steps"][0]["env"]["SHA"], "${{ inputs.sha }}")
        self.assertEqual({job_id: (job.get("environment"), job.get("needs"), job.get("if")) for job_id, job in jobs.items()}, {
            "guard": (None, None, None),
            "staging": ("staging", "guard", "inputs.action == 'staging' || inputs.action == 'catalogue-staging'"),
            "production": ("production", "guard", "inputs.action == 'production' || inputs.action == 'drain' || inputs.action == 'catalogue-production'"),
        })
        for job_id in ("staging", "production"):
            steps = jobs[job_id]["steps"]
            probe = next(step for step in steps if step.get("name") == "Verify the served catalogue")
            self.assertEqual(probe["if"], "startsWith(inputs.action, 'catalogue-')")
            self.assertIn('music-deploy.py catalogue --env "$TARGET" --sha "$SHA"', probe["run"])
            for step in steps[steps.index(probe) + 1:]:
                self.assertIn(step["if"], ("inputs.action == 'staging'", "inputs.action == 'production'",
                                           "inputs.action == 'drain'", "inputs.action == 'production' || inputs.action == 'drain'"))
            self.assertEqual(steps[0]["with"], {"ref": "${{ needs.guard.outputs.sha }}", "persist-credentials": "false"})
            deploys = [step["run"] for step in steps if "wrangler deploy" in str(step.get("run"))]
            self.assertEqual(len(deploys), 1)
            self.assertIn('--config "$config"' if job_id == "staging" else "--config music.wrangler.toml", deploys[0])
            self.assertIn('--tag "$SHA"', deploys[0])
            relay = f'music-deploy.py deploy-followups --env {job_id} --sha "$SHA"'
            self.assertLess(deploys[0].index(relay), deploys[0].index("wrangler deploy"))
            if job_id == "production":
                self.assertIn('if [ "$ACTION" = production ] && [ -f music-followups.wrangler.toml ]; then', deploys[0])
            self.assertTrue(all("CLOUDFLARE_API_TOKEN" not in str(step) for step in steps[:3]))
        names = [step.get("name") for step in jobs["production"]["steps"]]
        gates = {step["name"]: step for step in jobs["production"]["steps"] if step.get("name")}
        for gate, action in (("Staging first and single-deployment handoff", "production"),
                             ("Drain only the SHA a successful production run uploaded", "drain")):
            self.assertLess(names.index(gate), names.index("Deploy"))
            self.assertEqual(gates[gate]["if"], f"inputs.action == '{action}'")
        for job_id in ("staging", "production"):
            deploy = next(step for step in jobs[job_id]["steps"] if step.get("name") == "Deploy")
            self.assertIn('test "$GITHUB_RUN_ATTEMPT" = 1', deploy["run"])
            recheck = jobs[job_id]["steps"][jobs[job_id]["steps"].index(deploy) - 1]
            self.assertEqual(recheck["name"], "Recheck that the admitted CI attempt is still current and green")
            self.assertIn({"run": "npm ci --ignore-scripts"}, jobs[job_id]["steps"])
        changed = deepcopy(self.workflows)
        del changed[name]["jobs"]["production"]["steps"][4]
        self.assertIn(f"{name}: reviewed music deploy graph changed", workflow_policy_errors(changed))

    def test_music_staging_interactions_require_an_explicit_staging_dispatch(self):
        workflow = self.workflows["deploy-music-production.yml"]
        jobs = workflow["jobs"]
        option = workflow["on"]["workflow_dispatch"]["inputs"]["staging_interactions"]
        self.assertEqual((option["type"], option["default"]), ("boolean", "false"))
        guard = jobs["guard"]["steps"][0]["run"]
        self.assertIn('if os.environ["STAGING_INTERACTIONS"] == "true" and action != "staging":', guard)
        self.assertNotIn("STAGING_INTERACTIONS", str(jobs["production"]))
        steps = {step.get("name"): step["run"] for step in jobs["staging"]["steps"] if "run" in step}
        deploy = steps["Deploy"]
        self.assertIn("pool=0", deploy)
        armed = deploy[deploy.index('if [ "$STAGING_INTERACTIONS" = true ]'):deploy.index("pool=2")]
        self.assertIn("python3 scripts/music-deploy.py qualify", armed)
        self.assertIn('Path("music.launch.toml").write_text', armed)
        self.assertIn('--var "MUSIC_POOL_SIZE:$pool" --var MUSIC_SMOKE_EXPIRES_AT:0', deploy)
        self.assertIn('--pool "$pool"', steps["Verify the served version"])
        self.assertIn("Previous production music dispatch", steps["Recheck that the admitted CI attempt is still current and green"])

    def test_music_qualification_uploads_staging_only_and_always_disarms(self):
        name = "deploy-music-staging.yml"
        self.assertFalse([error for error in workflow_policy_errors(self.workflows) if name in error])
        workflow = self.workflows[name]
        job = workflow["jobs"]["qualify"]
        self.assertEqual(list(workflow["on"]), ["workflow_dispatch"])
        self.assertEqual(workflow["permissions"], {})
        self.assertEqual(workflow["concurrency"]["group"], "deploy-music")
        self.assertEqual(job["if"], "github.ref == 'refs/heads/main' && github.ref_protected && github.run_attempt == 1")
        self.assertEqual(job["environment"], "staging")
        deploys = [step for step in job["steps"] if "wrangler deploy" in str(step.get("run"))]
        self.assertEqual([step["name"] for step in deploys], ["Upload armed and run the qualification joins", "Re-upload disarmed and verify the served pool"])
        self.assertIn("--config music.qualify.toml --env staging", deploys[0]["run"])
        self.assertIn("--config music.wrangler.toml --env staging", deploys[1]["run"])
        for step in deploys:
            self.assertNotIn("--env production", step["run"])
            # deploy-music-production's staging-first proof never accepts these uploads.
            self.assertIn('--message "music qualify run $GITHUB_RUN_ID', step["run"])
            relay = 'music-deploy.py deploy-followups --env staging --sha "$GITHUB_SHA"'
            self.assertLess(step["run"].index(relay), step["run"].index("wrangler deploy"))
        self.assertIn('if [ "$JOINS" = 0 ]; then', deploys[1]["run"])
        self.assertEqual(deploys[1]["if"], "always() && (inputs.joins == '0' || steps.armed.outputs.uploaded == 'true')")
        self.assertIn("--pool 0", deploys[1]["run"])
        for identity in (1, 2, 3):
            self.assertIn(f'MUSIC_BOT_TOKEN_{identity}: "disarmed"', deploys[1]["run"])
        self.assertLess(deploys[0]["run"].index("music-deploy.py qualify"), deploys[0]["run"].index("wrangler deploy"))
        self.assertLess(deploys[0]["run"].index("deploy-music-production.yml/runs"), deploys[0]["run"].index("wrangler deploy"))
        # The first join waits for the freshly enabled route to serve the armed Worker.
        self.assertLess(deploys[0]["run"].index('== 401 ]] && break'), deploys[0]["run"].index("for (( join = 1;"))
        self.assertIn("--var MUSIC_POOL_SIZE:0 --var MUSIC_SMOKE_EXPIRES_AT:0", deploys[1]["run"])
        self.assertLess(deploys[0]["run"].index('"uploaded=true"'), deploys[0]["run"].index("wrangler deploy"))
        # Pool 1 arms only S1; S2 stays off Cloudflare as the DAVE listener, ready before the first join.
        self.assertIn('pool=1', deploys[0]["run"])
        self.assertIn('pool=3', deploys[0]["run"])
        self.assertIn('--var "MUSIC_POOL_SIZE:$pool"', deploys[0]["run"])
        self.assertIn('player_2=disarmed', deploys[0]["run"])
        self.assertIn('music_gate.py saturation "$status"', deploys[0]["run"])
        self.assertIn("secrets.MUSIC_STAGING_S3_TOKEN", deploys[0]["env"]["MUSIC_BOT_TOKEN_3"])
        self.assertLess(deploys[0]["run"].index('grep -c \'"music listener ready"\') -gt 0 ]] && break'), deploys[0]["run"].index("for (( join = 1;"))
        self.assertIn('music_gate.py "$JOINS" "$scratch/listener"', deploys[0]["run"])
        armed = deploys[0]["run"]
        self.assertLess(armed.index("unset MUSIC_BOT_TOKEN_1 MUSIC_BOT_TOKEN_2 MUSIC_BOT_TOKEN_3"), armed.index("held=$(gh api"))
        join_loop = armed.split("for (( join = 1;", 1)[1]
        before_post = join_loop.split("do\n", 1)[1].split(': > "$scratch/receipt"', 1)[0]
        for running in ("true", "false"):
            result = subprocess.run(
                ["bash", "-eu", "-c", f"docker() {{ echo {running}; }}\n{before_post}\necho post"],
                env={**os.environ, "join": "2"}, capture_output=True, text=True, timeout=5,
            )
            self.assertEqual(result.returncode, 0 if running == "true" else 1)
            self.assertEqual("post" in result.stdout, running == "true")
        collect = next(line for line in armed.splitlines() if '> "$scratch/listener"' in line)
        with tempfile.TemporaryDirectory() as scratch:
            log = b'{"listener":{}}'.ljust(1024) + b"x\n"
            for status in (0, 1):
                result = subprocess.run(
                    ["bash", "-o", "pipefail", "-c", f"docker() {{ cat; return {status}; }}\n{collect}"],
                    env={**os.environ, "scratch": scratch}, input=log, capture_output=True, timeout=5,
                )
                self.assertEqual(result.returncode, status)
                self.assertEqual(Path(scratch, "listener").read_bytes(), log[:1025])
        changed = deepcopy(self.workflows)
        changed[name]["jobs"]["qualify"]["environment"] = "production"
        self.assertIn(f"{name}: reviewed music deploy graph changed", workflow_policy_errors(changed))

    def test_new_job_or_workflow_is_not_an_unapproved_deploy_route(self):
        for name in self.workflows:
            with self.subTest(name=name):
                workflows = deepcopy(self.workflows)
                workflows[name]["jobs"]["alternate"] = {"uses": "./.github/workflows/deploy-staging.yml"}
                self.assertTrue(workflow_policy_errors(workflows))
        workflows = deepcopy(self.workflows)
        workflows["alternate.yml"] = {"jobs": {"deploy": {"run": "wrangler deploy"}}}
        self.assertTrue(workflow_policy_errors(workflows))

    def test_pr_size_weekly_keeps_read_only_tally(self):
        workflow = self.workflows["pr-size.yml"]
        weekly = workflow["jobs"]["pr-size-weekly"]
        self.assertEqual(workflow["on"]["schedule"], [{"cron": "17 7 * * 1"}])
        self.assertEqual(weekly["permissions"], {
            "contents": "read", "issues": "read", "pull-requests": "read",
        })
        self.assertNotIn("with", weekly)
        workflows = deepcopy(self.workflows)
        workflows["pr-size.yml"]["jobs"]["pr-size-weekly"]["with"] = {"advisory-label": "true"}
        self.assertIn("pr-size.yml:pr-size-weekly: weekly tally must use the reusable defaults",
                      workflow_policy_errors(workflows))

    def test_production_dispatch_safety_rules_are_pinned(self):
        # 10-20 incidents: a manual deploy without takeover left production
        # fenced (13:31Z), the rollback then refused for want of a human
        # reviewer, and a forced drill degraded production (20:54Z).
        production = self.workflows["deploy-production.yml"]
        self.assertEqual(production_errors(production), [])
        guard_step = production["jobs"]["guard"]["steps"][0]

        def without(pin):
            def change(w):
                step = w["jobs"]["guard"]["steps"][0]
                self.assertIn(pin, step["run"])
                step["run"] = step["run"].replace(pin, "")
            return change

        mutations = {
            "takeover defaults false": lambda w: w["on"]["workflow_dispatch"]["inputs"]["takeover"]
                .__setitem__("default", False),
            "cutover_hold removed": lambda w: w["on"]["workflow_dispatch"]["inputs"].pop("cutover_hold"),
            "cutover_hold defaults true": lambda w: w["on"]["workflow_dispatch"]["inputs"]["cutover_hold"]
                .__setitem__("default", True),
            "cutover_hold not wired": lambda w: w["jobs"]["guard"]["steps"][0]["env"].pop("CUTOVER_HOLD"),
            "deploy takeover default dropped":
                without('takeover = "false" if cutover_hold == "true" else "true"'),
            "snapshot workflow binding dropped":
                without('PRODUCTION_WORKFLOW = ".github/workflows/deploy-production.yml"'),
            "snapshot path dropped":
                without('snapshot_run = verified_rollback_snapshot() if not reviewers and mode == "rollback" else None'),
            "snapshot pagination dropped":
                without('collection(f"repos/{repo}/actions/artifacts"'),
            "snapshot target binding dropped": without("target != (version, image, sha)"),
            "snapshot provenance dropped": without('receipt.get("provenance_complete") is not True'),
            "snapshot fork filter dropped":
                without('origin.get("head_repository_id") != origin.get("repository_id")'),
        }
        self.assertIn("inputs.cutover_hold", str(guard_step))
        for label, change in mutations.items():
            with self.subTest(label):
                workflow = deepcopy(production)
                change(workflow)
                self.assertTrue(production_errors(workflow), label)

    def test_production_apply_uses_the_protected_preflight_epoch(self):
        jobs = self.workflows["deploy-production.yml"]["jobs"]
        prepare = jobs["release-prepare"]
        preflight = next(step for step in prepare["steps"] if step.get("id") == "preflight")
        self.assertEqual(preflight["run"], "python3 scripts/production_release.py prepare")
        self.assertEqual(prepare["outputs"].get("epoch"), "${{ steps.preflight.outputs.epoch }}")
        apply = jobs["release-apply"]
        self.assertIn("release-prepare", apply["needs"])
        transaction = next(step for step in apply["steps"] if step.get("run") == "python3 scripts/production_release.py apply")
        self.assertEqual(transaction["env"].get("RELEASE_PREFLIGHT_EPOCH"), "${{ needs.release-prepare.outputs.epoch }}")

    def test_attendance_dispatch_title_identifies_the_plan_producer(self):
        production = self.workflows["deploy-production.yml"]
        self.assertEqual(production.get("run-name"),
                         "${{ github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main' "
                         "&& github.ref_protected && inputs.release_plan_run_id != '' "
                         "&& format('attendance release plan {0}', inputs.release_plan_run_id) || 'deploy-production' }}")

    def test_soak_rejects_unsafe_handoffs(self):
        self.assertTrue(admitted_soak(self.workflows))
        for mutate in (
            lambda w: w["deploy-production.yml"]["jobs"]["soak"]["secrets"].pop("STAGING_METRICS_SCRAPE_TOKEN"),
            lambda w: w[STAGING_SOAK]["jobs"]["finish"]["needs"].remove("voice"),
            lambda w: w[STAGING_SOAK]["jobs"]["begin"]["outputs"].pop("baseline_id"),
            lambda w: w[STAGING_SOAK]["jobs"]["finish"]["steps"].pop(3),
            lambda w: w[STAGING_SOAK]["jobs"]["finish"]["steps"].pop(10),
        ):
            changed = deepcopy(self.workflows)
            mutate(changed)
            self.assertFalse(admitted_soak(changed))
        start_upload = self.workflows[STAGING_SOAK]["jobs"]["begin"]["steps"][-1]
        self.assertEqual(start_upload["if"], "always() && steps.staging-use-begin.outcome != 'skipped'")

    def test_soak_rejects_checkout_missing_a_transitive_import(self):
        self.assertTrue(admitted_soak(self.workflows))
        for job in ("begin", "finish"):
            with self.subTest(job=job):
                changed = deepcopy(self.workflows)
                steps = changed[STAGING_SOAK]["jobs"][job]["steps"]
                checkout = deepcopy(steps[1])  # Break the YAML alias to mutate only this job.
                paths = checkout["with"]["sparse-checkout"].splitlines(keepends=True)
                paths.remove("/wrangler/src/metrics-scrape.ts\n")
                checkout["with"]["sparse-checkout"] = "".join(paths)
                steps[1] = checkout
                self.assertFalse(admitted_soak(changed))

    def test_production_schema_gate_shape_is_pinned_and_mutations_fail(self):
        import copy
        production = self.workflows["deploy-production.yml"]
        self.assertEqual(production_schema_gate_errors(production), [])
        self.assertEqual(production_errors(production), [])
        for mutate in (
            lambda w: w["jobs"]["schema-gate"].__setitem__("environment", "production-migrate-apply"),
            lambda w: w["jobs"]["schema-gate"].__setitem__("if", "github.ref == 'refs/heads/main'"),
            lambda w: w["jobs"]["schema-gate"].__setitem__("needs", "production"),
            lambda w: w["jobs"]["schema-gate"]["steps"][1]["with"].pop("sparse-checkout"),
            lambda w: w["jobs"]["schema-gate"]["steps"][1]["with"].__setitem__(
                "sparse-checkout-cone-mode", "true"),
            lambda w: w["jobs"]["schema-gate"]["steps"][1]["with"].__setitem__(
                "ref", "${{ needs.guard.outputs.sha }}"),
            lambda w: w["jobs"]["production"].__setitem__("needs", "guard"),
            lambda w: w["jobs"]["production"].__setitem__("needs", ["schema-gate"]),
            lambda w: w["jobs"]["schema-gate"]["steps"][4].__setitem__("run", "wrangler deploy"),
            lambda w: w["jobs"]["schema-gate"]["steps"][4].__setitem__(
                "run", w["jobs"]["schema-gate"]["steps"][4]["run"].replace(
                    "python3 tooling/scripts/", "python3 scripts/")),
            lambda w: w["jobs"]["schema-gate"]["steps"][4].__setitem__(
                "run", w["jobs"]["schema-gate"]["steps"][4]["run"].replace(
                    "python3 tooling/", "PYTHONPATH=scripts python3 tooling/")),
            lambda w: w["jobs"]["schema-gate"]["steps"][4].get("env", {}).__setitem__(
                "PYTHONPATH", "scripts"),
            lambda w: w["jobs"]["schema-gate"]["steps"][4]["env"].__setitem__('BASH_ENV', 'scripts/evil.sh'),
            lambda w: w["jobs"]["schema-gate"]["steps"][4]["env"].__setitem__('PATH', './bin:/usr/bin'),
            lambda w: w["jobs"]["schema-gate"]["steps"][4]["env"].__setitem__('LD_PRELOAD', './evil.so'),
            lambda w: w["jobs"]["schema-gate"]["steps"][4].__setitem__('if', 'false'),
            lambda w: w["jobs"]["schema-gate"]["steps"][4].__setitem__('continue-on-error', True),
            lambda w: w["jobs"]["schema-gate"]["steps"][4].__setitem__('working-directory', 'scripts'),
            lambda w: w["jobs"]["schema-gate"].__setitem__("env", {"PYTHONPATH": "scripts"}),
            lambda w: w["jobs"]["schema-gate"].__setitem__("continue-on-error", True),
            lambda w: w["jobs"]["schema-gate"].__setitem__(
                "defaults", {"run": {"working-directory": "scripts"}}),
            lambda w: w.__setitem__("env", {"PYTHONPATH": "scripts"}),
            lambda w: w.__setitem__("defaults", {"run": {"shell": "sh"}}),
            lambda w: w["jobs"]["schema-gate"]["steps"][3].__setitem__(
                "run", w["jobs"]["schema-gate"]["steps"][3]["run"] + '\necho "BASH_ENV=$PWD/evil.sh" >> "$GITHUB_ENV"'),
            lambda w: w["jobs"]["schema-gate"]["steps"][2].__setitem__(
                "run", w["jobs"]["schema-gate"]["steps"][2]["run"] + "cp scripts/ci/production_schema_gate.py tooling/scripts/ci/\n"),
            lambda w: w["jobs"]["schema-gate"]["steps"][3].__setitem__("env", {"RUSTFLAGS": "-C link-arg=x"}),
            lambda w: w["jobs"]["schema-gate"]["steps"][0]["with"].__setitem__("persist-credentials", "true"),
            lambda w: w["jobs"]["schema-gate"]["steps"][0].__setitem__("uses", "actions/checkout@v7"),
            lambda w: w["jobs"]["schema-gate"]["steps"][1].__setitem__("uses", "actions/checkout@v7"),
            lambda w: w["jobs"]["schema-gate"]["steps"][0]["with"].__setitem__("ref", "${{ github.sha }}"),
            lambda w: w["jobs"]["schema-gate"]["container"].__setitem__("env", {"PYTHONPATH": "scripts"}),
            lambda w: w["jobs"]["schema-gate"]["container"].__setitem__("options", "--env BASH_ENV=x"),
            lambda w: w["jobs"]["schema-gate"].__setitem__("services", {"db": {"image": "x"}}),
            lambda w: w["jobs"]["schema-gate"]["steps"][4].get("env", {}).__setitem__(
                "LEAK", "${{ secrets.TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL }}"),
            lambda w: w["jobs"]["schema-gate"]["steps"][4].get("env", {}).__setitem__(
                "TWO_BOT_PRODUCTION_BRANCH_ID", ""),
        ):
            changed = copy.deepcopy(production)
            mutate(changed)
            self.assertNotEqual(production_schema_gate_errors(changed), [])

    def test_production_deploy_needs_prod_schema_gate(self):
        production = self.workflows["deploy-production.yml"]
        self.assertEqual(production_schema_gate_errors(production), [])
        needs = production["jobs"]["production"]["needs"]
        needs = [needs] if isinstance(needs, str) else needs
        self.assertIn("guard", needs)
        self.assertIn("schema-gate", needs)
        self.assertEqual(production["jobs"]["schema-gate"].get("needs"), ["guard", "release-apply"])
        self.assertEqual(production["jobs"]["schema-gate"].get("environment"),
                         "production-migrate-plan")
        self.assertEqual(production["jobs"]["schema-gate"].get("if"), PRODUCTION_GATE_IF)

    def test_production_roles_gate_shape_is_pinned_and_mutations_fail(self):
        import copy
        production = self.workflows["deploy-production.yml"]
        self.assertEqual(production_roles_gate_errors(production), [])
        self.assertEqual(production_errors(production), [])
        for mutate in (
            lambda w: w["jobs"]["roles-gate"].__setitem__("environment", "production-migrate-apply"),
            lambda w: w["jobs"]["roles-gate"].__setitem__("if", "github.ref == 'refs/heads/main'"),
            lambda w: w["jobs"]["roles-gate"].__setitem__("needs", "production"),
            lambda w: w["jobs"]["production"].__setitem__("needs", ["guard", "schema-gate"]),
            lambda w: w["jobs"]["roles-gate"]["steps"][4].__setitem__("run", "wrangler deploy"),
            lambda w: w["jobs"]["roles-gate"]["steps"][4].get("env", {}).__setitem__(
                "LEAK", "${{ secrets.TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL }}"),
            lambda w: w["jobs"]["roles-gate"]["steps"][4].get("env", {}).__setitem__(
                "TWO_BOT_PRODUCTION_BRANCH_ID", ""),
            lambda w: w["jobs"]["roles-gate"]["steps"][4].__setitem__("if", "${{ false }}"),
            lambda w: w["jobs"]["roles-gate"].__setitem__("if", "${{ false }}"),
            lambda w: w["jobs"]["roles-gate"]["steps"][4].__setitem__("continue-on-error", True),
            lambda w: w["jobs"]["roles-gate"].__setitem__("continue-on-error", True),
            lambda w: w["jobs"]["roles-gate"]["steps"][4].__setitem__(
                "run", w["jobs"]["roles-gate"]["steps"][4]["run"] + " || true"),
            lambda w: w["jobs"]["roles-gate"]["steps"][4].get("env", {}).__setitem__(
                "MODE", "rollback"),
            lambda w: w["jobs"]["roles-gate"]["steps"][4].get("env", {}).__setitem__(
                "ALLOW_UNSTAGED", "true"),
        ):
            changed = copy.deepcopy(production)
            mutate(changed)
            self.assertNotEqual(production_roles_gate_errors(changed), [])

    def test_production_roles_gate_tooling_checkout_is_exact(self):
        import copy
        production = self.workflows["deploy-production.yml"]
        self.assertEqual(production_roles_gate_errors(production), [])
        tooling = production["jobs"]["roles-gate"]["steps"][1]["with"]
        sparse_paths = tooling["sparse-checkout"]
        for key, value in (
            ("ref", "${{ needs.guard.outputs.sha }}"),
            ("path", "source"),
            ("persist-credentials", "true"),
            ("fetch-depth", "0"),
            ("sparse-checkout", None),
            ("sparse-checkout", sparse_paths.replace("/scripts/script_intake.py\n", "")),
            ("sparse-checkout", sparse_paths + "/scripts/\n"),
            ("sparse-checkout-cone-mode", "true"),
            ("filter", "tree:0"),
        ):
            with self.subTest(key=key, value=value):
                changed = copy.deepcopy(production)
                changed_tooling = changed["jobs"]["roles-gate"]["steps"][1]["with"]
                if value is None:
                    del changed_tooling[key]
                else:
                    changed_tooling[key] = value
                self.assertEqual(production_roles_gate_errors(changed), [
                    "deploy-production.yml:roles-gate: tooling checkout must use only the reviewed paths "
                    "at the workflow commit",
                ])

    def test_production_deploy_needs_prod_roles_gate(self):
        production = self.workflows["deploy-production.yml"]
        self.assertEqual(production_roles_gate_errors(production), [])
        needs = production["jobs"]["production"]["needs"]
        needs = [needs] if isinstance(needs, str) else needs
        self.assertIn("guard", needs)
        self.assertIn("schema-gate", needs)
        self.assertIn("roles-gate", needs)
        self.assertEqual(production["jobs"]["roles-gate"].get("needs"), ["guard", "release-apply"])
        self.assertEqual(production["jobs"]["roles-gate"].get("environment"),
                         "production-migrate-plan")
        self.assertEqual(production["jobs"]["roles-gate"].get("if"), PRODUCTION_GATE_IF)

    def test_staging_migrate_runner_shape_is_pinned(self):
        # TOG-11572: the slice's own workflow must satisfy its carve-out, and
        # every widening (extra trigger, dropped input, lost environment,
        # retargeted runner, wrangler/probe step) must fail closed here.
        migrate = self.workflows["staging-migrate.yml"]
        self.assertEqual(staging_migrate_errors(migrate), [])
        self.assertEqual(workflow_policy_errors(self.workflows), [])

        def mutated(change):
            workflow = deepcopy(migrate)
            change(workflow)
            return staging_migrate_errors(workflow)

        for option, value in (("sparse-checkout", "/scripts/\n"),
                              ("sparse-checkout", "/scripts/ci/staging_migrate_claim.py\n"),
                              ("sparse-checkout-cone-mode", "true")):
            with self.subTest(checkout={option: value}):
                def change_checkout(w):
                    w["jobs"]["claim"]["steps"][0]["with"][option] = value
                self.assertTrue(mutated(change_checkout))

        for trigger in ("push", "pull_request", "schedule", "workflow_call"):
            with self.subTest(trigger=trigger):
                self.assertTrue(mutated(lambda w, t=trigger: w["on"].update({t: ""})))
        for missing in ("acl_plan_ref", "plan_manifest_sha256", "plan_run_id"):
            with self.subTest(missing=missing):
                def drop(w, missing=missing):
                    del w["on"]["workflow_dispatch"]["inputs"][missing]
                self.assertTrue(mutated(drop))
        with self.subTest(widened="plan-required"):
            def require(w):
                w["on"]["workflow_dispatch"]["inputs"]["plan_manifest_sha256"]["required"] = True
            self.assertTrue(mutated(require))
        with self.subTest(mode="apply-default"):
            def widen(w):
                mode = w["on"]["workflow_dispatch"]["inputs"]["mode"]
                mode["default"] = "apply"
            self.assertTrue(mutated(widen))
        with self.subTest(missing="apply-job"):
            def drop(w):
                del w["jobs"]["apply"]
            self.assertTrue(mutated(drop))
        for job_id in ("plan", "apply"):
            for key, value in (("environment", None), ("environment", "production"),
                               ("if", None), ("if", "${{ always() }}"),
                               ("runs-on", "ubuntu-latest-16-cores")):
                with self.subTest(job=job_id, job_key=key, value=value):
                    def change(w, key=key, value=value, job_id=job_id):
                        job = w["jobs"][job_id]
                        if value is None:
                            job.pop(key, None)
                        else:
                            job[key] = value
                    self.assertTrue(mutated(change))
        for job_id in ("plan", "apply"):
            for step in ({"run": "npx wrangler deploy"},
                         {"run": 'curl "$STAGING_WORKER_URL/readyz"'}):
                with self.subTest(job=job_id, deploy_step=step):
                    def add(w, s=step, job_id=job_id):
                        w["jobs"][job_id]["steps"].append(s)
                    self.assertTrue(mutated(add))
        # Credential split holds for the whole job mapping, not just step env:
        # a binding exported at job level (or smuggled through any other key,
        # in any case) reaches every step of the wrong job.
        migrator_secret = "${{ secrets.TWO_BOT_STAGING_MIGRATOR_DATABASE_URL }}"
        plan_secret = "${{ secrets.TWO_BOT_STAGING_PLAN_DATABASE_URL }}"
        for job_id, wrong_binding, wrong_secret in (
                ("plan", "TWO_BOT_STAGING_MIGRATOR_DATABASE_URL", migrator_secret),
                ("apply", "TWO_BOT_STAGING_PLAN_DATABASE_URL", plan_secret)):
            with self.subTest(job=job_id, wrong_binding="job-level-env"):
                def leak(w, job_id=job_id, wrong_binding=wrong_binding, wrong_secret=wrong_secret):
                    w["jobs"][job_id].setdefault("env", {})[wrong_binding] = wrong_secret
                self.assertTrue(mutated(leak))
            with self.subTest(job=job_id, wrong_binding="lowercase-job-level-env"):
                def leak(w, job_id=job_id, wrong_binding=wrong_binding, wrong_secret=wrong_secret):
                    w["jobs"][job_id].setdefault("env", {})["DB"] = wrong_secret.lower()
                self.assertTrue(mutated(leak))
            with self.subTest(job=job_id, wrong_binding="step-with"):
                def leak(w, job_id=job_id, wrong_secret=wrong_secret):
                    w["jobs"][job_id]["steps"].append(
                        {"uses": "actions/cache@pinned", "with": {"key": wrong_secret}})
                self.assertTrue(mutated(leak))
            with self.subTest(job=job_id, wrong_binding="step-run"):
                def leak(w, job_id=job_id, wrong_secret=wrong_secret):
                    w["jobs"][job_id]["steps"].append({"run": f"echo {wrong_secret}"})
                self.assertTrue(mutated(leak))
            for blanket in ("${{ toJSON(secrets) }}", "${{ secrets['TWO_BOT_STAGING_X'] }}"):
                with self.subTest(job=job_id, blanket=blanket):
                    def leak(w, job_id=job_id, blanket=blanket):
                        w["jobs"][job_id].setdefault("env", {})["ALL"] = blanket
                    self.assertTrue(mutated(leak))
        with self.subTest(plan="own-binding-at-job-level"):
            # Positive control: relocating the job's own binding to job `env`
            # is still that job reading only its own credential.
            def relocate(w):
                job = w["jobs"]["plan"]
                job["env"] = {"TWO_BOT_STAGING_PLAN_DATABASE_URL": plan_secret}
                for step in job["steps"]:
                    step.get("env", {}).pop("TWO_BOT_STAGING_PLAN_DATABASE_URL", None)
            self.assertEqual(mutated(relocate), [])
        with self.subTest(plan="no-own-binding"):
            def drop(w):
                job = w["jobs"]["plan"]
                for step in job["steps"]:
                    step.get("env", {}).pop("TWO_BOT_STAGING_PLAN_DATABASE_URL", None)
            self.assertTrue(mutated(drop))
        with self.subTest(apply="no-needs"):
            def drop(w):
                del w["jobs"]["apply"]["needs"]
            self.assertTrue(mutated(drop))
        with self.subTest(apply="always-runs"):
            def widen(w):
                w["jobs"]["apply"]["if"] = "github.ref == 'refs/heads/main'"
            self.assertTrue(mutated(widen))
        with self.subTest(environments="swapped"):
            def swap(w):
                w["jobs"]["plan"]["environment"] = "staging-migrate-apply"
                w["jobs"]["apply"]["environment"] = "staging-migrate-plan"
            self.assertTrue(mutated(swap))
        # The plan hash binds apply to the reviewed plan: dropping either
        # runner flag from apply, or the plan manifest upload, must fail.
        with self.subTest(apply="no-plan-hash-flag"):
            def drop_hash(w):
                for step in w["jobs"]["apply"]["steps"]:
                    if "--plan-manifest-sha256" in str(step.get("run", "")):
                        step["run"] = step["run"].replace("--plan-manifest-sha256 \"$PLAN_MANIFEST_SHA256\" ", "")
            self.assertTrue(mutated(drop_hash))
        with self.subTest(apply="no-plan-run-flag"):
            def drop_run(w):
                for step in w["jobs"]["apply"]["steps"]:
                    if "--plan-run-id" in str(step.get("run", "")):
                        step["run"] = step["run"].replace("--plan-run-id \"$PLAN_RUN_ID\" ", "")
            self.assertTrue(mutated(drop_run))
        with self.subTest(plan="hash-flags"):
            def widen(w):
                for step in w["jobs"]["plan"]["steps"]:
                    if "--expected-pending" in str(step.get("run", "")):
                        step["run"] = step["run"].replace(
                            "--expected-pending \"$EXPECTED_PENDING\"",
                            "--expected-pending \"$EXPECTED_PENDING\" --plan-manifest-sha256 \"$PLAN_MANIFEST_SHA256\"")
            self.assertTrue(mutated(widen))
        with self.subTest(plan="no-manifest-upload"):
            def drop_upload(w):
                w["jobs"]["plan"]["steps"] = [
                    step for step in w["jobs"]["plan"]["steps"]
                    if "upload-artifact" not in str(step.get("uses", ""))
                ]
            self.assertTrue(mutated(drop_upload))
        # Provenance anchor (TOG-15157 gap 2): dropping the producing-run
        # fetch, its run-id binding, its failure-closed posture or the
        # runner's manifest-path flag must fail; widening plan with either
        # end of the anchor, or widening the apply token grant, must fail.
        with self.subTest(apply="no-provenance-fetch"):
            def drop_fetch(w):
                w["jobs"]["apply"]["steps"] = [
                    step for step in w["jobs"]["apply"]["steps"]
                    if "download-artifact" not in str(step.get("uses", ""))
                ]
            self.assertTrue(mutated(drop_fetch))
        with self.subTest(apply="no-provenance-run-id"):
            def drop_run_id(w):
                for step in w["jobs"]["apply"]["steps"]:
                    with_ = step.get("with", {})
                    if "download-artifact" in str(step.get("uses", "")) and "run-id" in with_:
                        del with_["run-id"]
            self.assertTrue(mutated(drop_run_id))
        with self.subTest(apply="provenance-fetch-continues-on-error"):
            def soften(w):
                for step in w["jobs"]["apply"]["steps"]:
                    if "download-artifact" in str(step.get("uses", "")):
                        step["continue-on-error"] = True
            self.assertTrue(mutated(soften))
        with self.subTest(apply="no-provenance-path-flag"):
            def drop_path(w):
                for step in w["jobs"]["apply"]["steps"]:
                    if "--plan-manifest-path" in str(step.get("run", "")):
                        step["run"] = step["run"].replace(
                            " --plan-manifest-path producing-plan/staging-migrate-manifest.json", "")
            self.assertTrue(mutated(drop_path))
        with self.subTest(plan="provenance-fetch"):
            def widen(w):
                w["jobs"]["plan"]["steps"].append(
                    {"uses": "actions/download-artifact@pinned",
                     "with": {"name": "staging-migrate-manifest"}})
            self.assertTrue(mutated(widen))
        with self.subTest(plan="provenance-path-flag"):
            def widen(w):
                for step in w["jobs"]["plan"]["steps"]:
                    if "--expected-pending" in str(step.get("run", "")):
                        step["run"] = step["run"].replace(
                            "--expected-pending \"$EXPECTED_PENDING\"",
                            "--expected-pending \"$EXPECTED_PENDING\" "
                            "--plan-manifest-path producing-plan/staging-migrate-manifest.json")
            self.assertTrue(mutated(widen))
        # Each mutation must differ from that job's pinned grant: plan keeps
        # contents:read only, apply carries exactly contents:read plus
        # actions:read. Narrowing apply (losing the provenance fetch) or
        # widening either job must fail.
        for job_id, permissions in (
                ("plan", {"contents": "read", "actions": "read"}),
                ("plan", {}),
                ("apply", {"contents": "read"}),
                ("apply", {"contents": "read", "actions": "read", "checks": "read"}),
                ("apply", {"contents": "write", "actions": "read"})):
            with self.subTest(job=job_id, permissions=permissions):
                def change(w, job_id=job_id, permissions=permissions):
                    w["jobs"][job_id]["permissions"] = permissions
                self.assertTrue(mutated(change))

    def test_staging_apply_approval_checkout_is_pinned(self):
        workflow = self.workflows["staging-migrate.yml"]
        self.assertEqual(staging_migrate_errors(workflow), [])

        def approval_checkout(workflow):
            return next(step["with"] for step in workflow["jobs"]["apply"]["steps"]
                        if step.get("with", {}).get("path") == "approval-tools")

        checkout = approval_checkout(workflow)
        self.assertIn("sparse-checkout", checkout)
        paths = checkout["sparse-checkout"]
        for changes in (
                {"sparse-checkout": None, "sparse-checkout-cone-mode": None},
                {"sparse-checkout": paths.replace("/scripts/build_identity.py\n", "")},
                {"sparse-checkout": paths + "/scripts/\n"},
                {"sparse-checkout-cone-mode": "true"},
                {"ref": "${{ inputs.source_sha }}"},
                {"persist-credentials": "true"}):
            with self.subTest(changes=changes):
                changed = deepcopy(workflow)
                options = approval_checkout(changed)
                for key, value in changes.items():
                    if value is None:
                        del options[key]
                    else:
                        options[key] = value
                self.assertEqual(staging_migrate_errors(changed), [
                    "staging-migrate.yml:apply: must load the verifier at the trusted workflow SHA",
                ])

        steps = workflow["jobs"]["apply"]["steps"]
        verifier = next(step for step in steps if step.get("name") == "Verify the native staging approval")
        _, *args = shlex.split(verifier["run"])
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            for pattern in paths.splitlines():
                path = pattern.removeprefix("/")
                destination = scratch / checkout["path"] / path
                destination.parent.mkdir(parents=True, exist_ok=True)
                destination.write_bytes((ROOT / path).read_bytes())
            # A missing manifest exercises startup without credentials or API calls.
            result = subprocess.run([sys.executable, "-B", "-S", *args], cwd=scratch,
                                    env={}, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, "staging migration approval evidence unavailable or malformed\n")

    def test_staging_events_read_shape_is_pinned(self):
        workflows = self.workflows
        self.assertEqual(staging_events_read_errors(workflows["staging-events-read.yml"]), [])

        def mutate(change):
            copy = deepcopy(workflows["staging-events-read.yml"])
            change(copy)
            return staging_events_read_errors(copy)

        def job(copy):
            return copy["jobs"]["read"]

        changes = {
            "push trigger": lambda w: w["on"].update({"push": {"branches": ["main"]}}),
            "schedule trigger": lambda w: w["on"].update({"schedule": [{"cron": "0 * * * *"}]}),
            "member input": lambda w: w["on"]["workflow_dispatch"]["inputs"].update(
                {"fixture_member": {"type": "string", "required": "true"}}),
            "guild input": lambda w: w["on"]["workflow_dispatch"]["inputs"].update(
                {"guild": {"type": "string", "required": "true"}}),
            "dropped end input": lambda w: w["on"]["workflow_dispatch"]["inputs"].pop("window_end"),
            "window default": lambda w: w["on"]["workflow_dispatch"]["inputs"]["window_start"].update(
                {"default": "2026-10-07T00:00:00Z"}),
            "optional window": lambda w: w["on"]["workflow_dispatch"]["inputs"]["window_end"].update(
                {"required": "false"}),
            "top-level permissions": lambda w: w.update({"permissions": {"contents": "read"}}),
            "workflow-level secret": lambda w: w.update(
                {"env": {"T": "${{ secrets.TWO_BOT_STAGING_EVENTS_RO_DATABASE_URL }}"}}),
            "cancelling concurrency": lambda w: w["concurrency"].update({"cancel-in-progress": "true"}),
            "shared concurrency group": lambda w: w["concurrency"].update({"group": "staging-lifecycle"}),
            "second job": lambda w: w["jobs"].update({"again": deepcopy(job(w))}),
            "wrong environment": lambda w: job(w).update({"environment": "staging"}),
            "production environment": lambda w: job(w).update({"environment": "production"}),
            "no environment": lambda w: job(w).pop("environment"),
            "branch condition removed": lambda w: job(w).pop("if"),
            "any branch": lambda w: job(w).update({"if": "github.ref != ''"}),
            "write grant": lambda w: job(w).update({"permissions": {"contents": "write"}}),
            "longer timeout": lambda w: job(w).update({"timeout-minutes": "30"}),
            "nonstandard runner": lambda w: job(w).update({"runs-on": "ubuntu-latest-16-cores"}),
            "legacy routing": lambda w: job(w).update(
                {"runs-on": LEGACY_ROUTED_RUNNER.format(job="check")}),
            "job-level secret": lambda w: job(w).update(
                {"env": {"T": "${{ secrets.TWO_BOT_STAGING_EVENTS_RO_DATABASE_URL }}"}}),
            "container": lambda w: job(w).update({"container": {"image": "postgres"}}),
            "step condition": lambda w: job(w)["steps"][1].update({"if": "always()"}),
            "continue on error": lambda w: job(w)["steps"][1].update({"continue-on-error": "true"}),
            "extra step": lambda w: job(w)["steps"].append({"run": "echo done"}),
            "persisted credentials": lambda w: job(w)["steps"][0]["with"].update(
                {"persist-credentials": "true"}),
            "unpinned checkout action": lambda w: job(w)["steps"][0].update({"uses": "actions/checkout@v7"}),
            "retargeted ref": lambda w: job(w)["steps"][0]["with"].update({"ref": "refs/heads/main"}),
            "retargeted repository": lambda w: job(w)["steps"][0]["with"].update({"repository": "other/repo"}),
            "retargeted path": lambda w: job(w)["steps"][0]["with"].update({"path": "another-checkout"}),
            "full-depth fetch": lambda w: job(w)["steps"][0]["with"].update({"fetch-depth": "0"}),
            "fetch filter override": lambda w: job(w)["steps"][0]["with"].update({"filter": "blob:limit=1m"}),
            "cone mode": lambda w: job(w)["steps"][0]["with"].update({"sparse-checkout-cone-mode": "true"}),
            "full checkout": lambda w: job(w)["steps"][0]["with"].pop("sparse-checkout"),
            "missing transitive import": lambda w: job(w)["steps"][0]["with"].update(
                {"sparse-checkout": "\n".join(EVENTS_READ_PATHS[:-1]) + "\n"}),
            "whole scripts directory": lambda w: job(w)["steps"][0]["with"].update({"sparse-checkout": "/scripts/\n"}),
            "extra secret": lambda w: job(w)["steps"][1]["env"].update(
                {"X": "${{ secrets.TWO_BOT_STAGING_MIGRATOR_DATABASE_URL }}"}),
            "dropped login secret": lambda w: job(w)["steps"][1]["env"].pop(
                "TWO_BOT_STAGING_EVENTS_RO_DATABASE_URL"),
            "dropped host pin": lambda w: job(w)["steps"][1]["env"].pop(
                "STAGING_EVENTS_READ_EXPECTED_HOST"),
            "blanket secrets": lambda w: job(w)["steps"][1]["env"].update({"ALL": "${{ toJSON(secrets) }}"}),
            "member as variable": lambda w: job(w)["steps"][1]["env"].update(
                {"STAGING_FIXTURE_MEMBER_ID": "${{ vars.STAGING_FIXTURE_MEMBER_ID }}"}),
            "member as input": lambda w: job(w)["steps"][1]["env"].update(
                {"STAGING_FIXTURE_MEMBER_ID": "${{ inputs.member }}"}),
            "inline expression": lambda w: job(w)["steps"][1].update(
                {"run": 'python3 scripts/staging_events_read.py --window-start "${{ inputs.window_start }}" '
                        '--window-end "$WINDOW_END" --output "staging-events-read-$RUN_ID.json"'}),
            "shell trace": lambda w: job(w)["steps"][1].update({"run": "set -x\n" + EVENTS_READ_COMMAND}),
            "other script": lambda w: job(w)["steps"][1].update(
                {"run": EVENTS_READ_COMMAND.replace("staging_events_read", "other")}),
            "wrangler action": lambda w: job(w)["steps"].insert(
                1, {"uses": "cloudflare/wrangler-action@pinned"}),
            "upload other file": lambda w: job(w)["steps"][2]["with"].update({"path": "*.json"}),
            "upload without retention": lambda w: job(w)["steps"][2]["with"].pop("retention-days"),
            "upload longer retention": lambda w: job(w)["steps"][2]["with"].update({"retention-days": "90"}),
            "upload may be empty": lambda w: job(w)["steps"][2]["with"].update({"if-no-files-found": "warn"}),
        }
        for label, change in changes.items():
            with self.subTest(change=label):
                self.assertTrue(mutate(change))
        # The inventory pin fails closed if the workflow disappears or gains a job.
        missing = deepcopy(workflows)
        del missing["staging-events-read.yml"]
        self.assertTrue(workflow_policy_errors(missing))
        self.assertEqual(workflow_policy_errors(workflows), [])

    def test_staging_events_read_starts_with_only_checkout_files(self):
        checkout = self.workflows["staging-events-read.yml"]["jobs"]["read"]["steps"][0]["with"]
        self.assertEqual(checkout["sparse-checkout-cone-mode"], "false")
        git_env = {"PATH": os.environ.get("PATH", os.defpath), "GIT_ALLOW_PROTOCOL": "file",
                   "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
        with tempfile.TemporaryDirectory(prefix="events-read-checkout-") as directory:
            root = Path(directory) / "checkout"

            def git(*args, stdin=None):
                result = subprocess.run(
                    ["git", "-c", f"safe.directory={ROOT}", *args], env=git_env,
                    input=stdin, capture_output=True, text=True, timeout=20,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                return result.stdout

            git("clone", "--quiet", "--shared", "--no-checkout", str(ROOT), str(root))
            git("-C", root, "sparse-checkout", "set", "--no-cone", "--stdin", stdin=checkout["sparse-checkout"])
            git("-C", root, "checkout", "--quiet", "--detach", "HEAD")
            tracked = git("-C", root, "ls-files", "-z").split("\0")
            materialized = {path for path in tracked if path and (root / path).is_file()}
            self.assertEqual(materialized, {pattern[1:] for pattern in EVENTS_READ_PATHS})
            result = subprocess.run(
                [sys.executable, "-I", "-B", "scripts/staging_events_read.py", "--help"],
                cwd=root, env={}, capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("--window-start", result.stdout)

    def test_staging_privacy_verify_checkout_cannot_retarget_the_reviewed_head(self):
        self.assertEqual(workflow_policy_errors(self.workflows), [])
        for key, value in (("ref", "unreviewed-branch"),
                           ("repository", "example/unreviewed"),
                           ("path", "other-checkout"),
                           ("sparse-checkout", "unreviewed"),
                           ("fetch-depth", "0")):
            with self.subTest(override=key):
                workflows = deepcopy(self.workflows)
                checkout = workflows["staging-privacy-verify-read.yml"]["jobs"]["read"]["steps"][0]
                checkout["with"][key] = value
                self.assertTrue(workflow_policy_errors(workflows),
                                "the secret-bearing read must use the reviewed workflow head")

    def test_staging_privacy_verify_read_shape_is_pinned(self):
        workflows = self.workflows
        self.assertEqual(staging_privacy_verify_read_errors(workflows["staging-privacy-verify-read.yml"]), [])

        def mutate(change):
            copy = deepcopy(workflows["staging-privacy-verify-read.yml"])
            change(copy)
            return staging_privacy_verify_read_errors(copy)

        def job(copy):
            return copy["jobs"]["read"]

        def guild(copy):
            return copy["on"]["workflow_dispatch"]["inputs"]["guild"]

        changes = {
            "push trigger": lambda w: w["on"].update({"push": {"branches": ["main"]}}),
            "schedule trigger": lambda w: w["on"].update({"schedule": [{"cron": "0 * * * *"}]}),
            "member input": lambda w: w["on"]["workflow_dispatch"]["inputs"].update(
                {"fixture_member": {"type": "string", "required": "true"}}),
            "window input": lambda w: w["on"]["workflow_dispatch"]["inputs"].update(
                {"window_start": {"type": "string", "required": "true"}}),
            "dropped guild input": lambda w: w["on"]["workflow_dispatch"]["inputs"].pop("guild"),
            "guild string type": lambda w: guild(w).update({"type": "string"}),
            "guild raw id option": lambda w: guild(w).update({"options": ["g", "h", "1545644954272137297"]}),
            "guild dropped h": lambda w: guild(w).update({"options": ["g"]}),
            "guild default": lambda w: guild(w).update({"default": "g"}),
            "optional guild": lambda w: guild(w).update({"required": "false"}),
            "top-level permissions": lambda w: w.update({"permissions": {"contents": "read"}}),
            "workflow-level secret": lambda w: w.update(
                {"env": {"T": "${{ secrets.TWO_BOT_STAGING_PRIVACY_RO_DATABASE_URL }}"}}),
            "cancelling concurrency": lambda w: w["concurrency"].update({"cancel-in-progress": "true"}),
            "shared concurrency group": lambda w: w["concurrency"].update({"group": "staging-lifecycle"}),
            "second job": lambda w: w["jobs"].update({"again": deepcopy(job(w))}),
            "wrong environment": lambda w: job(w).update({"environment": "staging"}),
            "production environment": lambda w: job(w).update({"environment": "production"}),
            "no environment": lambda w: job(w).pop("environment"),
            "branch condition removed": lambda w: job(w).pop("if"),
            "any branch": lambda w: job(w).update({"if": "github.ref != ''"}),
            "write grant": lambda w: job(w).update({"permissions": {"contents": "write"}}),
            "longer timeout": lambda w: job(w).update({"timeout-minutes": "30"}),
            "nonstandard runner": lambda w: job(w).update({"runs-on": "ubuntu-latest-16-cores"}),
            "legacy routing": lambda w: job(w).update(
                {"runs-on": LEGACY_ROUTED_RUNNER.format(job="check")}),
            "job-level secret": lambda w: job(w).update(
                {"env": {"T": "${{ secrets.TWO_BOT_STAGING_PRIVACY_RO_DATABASE_URL }}"}}),
            "container": lambda w: job(w).update({"container": {"image": "postgres"}}),
            "step condition": lambda w: job(w)["steps"][1].update({"if": "always()"}),
            "continue on error": lambda w: job(w)["steps"][1].update({"continue-on-error": "true"}),
            "extra step": lambda w: job(w)["steps"].append({"run": "echo done"}),
            "persisted credentials": lambda w: job(w)["steps"][0]["with"].update(
                {"persist-credentials": "true"}),
            "changed checkout pin": lambda w: job(w)["steps"][0].update({"uses": "actions/checkout@v7"}),
            "fetch filter override": lambda w: job(w)["steps"][0]["with"].update({"filter": "blob:none"}),
            "cone mode": lambda w: job(w)["steps"][0]["with"].update({"sparse-checkout-cone-mode": "true"}),
            "full checkout": lambda w: job(w)["steps"][0]["with"].pop("sparse-checkout"),
            "broader checkout": lambda w: job(w)["steps"][0]["with"].update({"sparse-checkout": "/scripts/\n"}),
            "missing transitive import": lambda w: job(w)["steps"][0]["with"].update(
                {"sparse-checkout": "\n".join(PRIVACY_VERIFY_READ_PATHS[:-1]) + "\n"}),
            "extra secret": lambda w: job(w)["steps"][1]["env"].update(
                {"X": "${{ secrets.TWO_BOT_STAGING_MIGRATOR_DATABASE_URL }}"}),
            "dropped login secret": lambda w: job(w)["steps"][1]["env"].pop(
                "TWO_BOT_STAGING_PRIVACY_RO_DATABASE_URL"),
            "dropped host pin": lambda w: job(w)["steps"][1]["env"].pop(
                "STAGING_PRIVACY_VERIFY_EXPECTED_HOST"),
            "dropped h pin": lambda w: job(w)["steps"][1]["env"].pop(
                "STAGING_PRIVACY_VERIFY_H_GUILD_ID"),
            "blanket secrets": lambda w: job(w)["steps"][1]["env"].update({"ALL": "${{ toJSON(secrets) }}"}),
            "member as variable": lambda w: job(w)["steps"][1]["env"].update(
                {"STAGING_FIXTURE_MEMBER_ID": "${{ vars.STAGING_FIXTURE_MEMBER_ID }}"}),
            "member as input": lambda w: job(w)["steps"][1]["env"].update(
                {"STAGING_FIXTURE_MEMBER_ID": "${{ inputs.member }}"}),
            "h pin as variable": lambda w: job(w)["steps"][1]["env"].update(
                {"STAGING_PRIVACY_VERIFY_H_GUILD_ID": "${{ vars.STAGING_PRIVACY_VERIFY_H_GUILD_ID }}"}),
            "inline expression": lambda w: job(w)["steps"][1].update(
                {"run": 'python3 scripts/staging_privacy_verify_read.py --guild "${{ inputs.guild }}" '
                        '--output "staging-privacy-verify-read-$RUN_ID.json"'}),
            "shell trace": lambda w: job(w)["steps"][1].update({"run": "set -x\n" + PRIVACY_VERIFY_READ_COMMAND}),
            "other script": lambda w: job(w)["steps"][1].update(
                {"run": PRIVACY_VERIFY_READ_COMMAND.replace("staging_privacy_verify_read", "other")}),
            "wrangler action": lambda w: job(w)["steps"].insert(
                1, {"uses": "cloudflare/wrangler-action@pinned"}),
            "upload other file": lambda w: job(w)["steps"][2]["with"].update({"path": "*.json"}),
            "upload without retention": lambda w: job(w)["steps"][2]["with"].pop("retention-days"),
            "upload longer retention": lambda w: job(w)["steps"][2]["with"].update({"retention-days": "90"}),
            "upload may be empty": lambda w: job(w)["steps"][2]["with"].update({"if-no-files-found": "warn"}),
        }
        for label, change in changes.items():
            with self.subTest(change=label):
                self.assertTrue(mutate(change))
        # The inventory pin fails closed if the workflow disappears or gains a job.
        missing = deepcopy(workflows)
        del missing["staging-privacy-verify-read.yml"]
        self.assertTrue(workflow_policy_errors(missing))
        self.assertEqual(workflow_policy_errors(workflows), [])

    def test_staging_privacy_verify_read_starts_with_only_checkout_files(self):
        checkout = self.workflows["staging-privacy-verify-read.yml"]["jobs"]["read"]["steps"][0]["with"]
        self.assertEqual(checkout["sparse-checkout-cone-mode"], "false")
        git_env = {"PATH": os.environ.get("PATH", os.defpath), "GIT_ALLOW_PROTOCOL": "file",
                   "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
        with tempfile.TemporaryDirectory(prefix="privacy-read-checkout-") as directory:
            root = Path(directory) / "checkout"

            def git(*args, stdin=None):
                result = subprocess.run(
                    ["git", "-c", f"safe.directory={ROOT}", *args], env=git_env,
                    input=stdin, capture_output=True, text=True, timeout=20,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                return result.stdout

            git("clone", "--quiet", "--shared", "--no-checkout", str(ROOT), str(root))
            git("-C", root, "sparse-checkout", "set", "--no-cone", "--stdin", stdin=checkout["sparse-checkout"])
            git("-C", root, "checkout", "--quiet", "--detach", "HEAD")
            tracked = git("-C", root, "ls-files", "-z").split("\0")
            materialized = {path for path in tracked if path and (root / path).is_file()}
            self.assertEqual(materialized, {pattern[1:] for pattern in PRIVACY_VERIFY_READ_PATHS})
            result = subprocess.run(
                [sys.executable, "-I", "-B", "scripts/staging_privacy_verify_read.py", "--help"],
                cwd=root, env={}, capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_staging_retention_census_shape_is_pinned(self):
        workflows = self.workflows
        self.assertEqual(staging_retention_census_errors(workflows["staging-retention-census.yml"]), [])

        def mutate(change):
            copy = deepcopy(workflows["staging-retention-census.yml"])
            change(copy)
            return staging_retention_census_errors(copy)

        def job(copy):
            return copy["jobs"]["census"]

        changes = {
            "push trigger": lambda w: w["on"].update({"push": {"branches": ["main"]}}),
            "schedule trigger": lambda w: w["on"].update({"schedule": [{"cron": "0 * * * *"}]}),
            "dispatch input": lambda w: w["on"].update(
                {"workflow_dispatch": {"inputs": {"mode": {"type": "string"}}}}),
            "top-level permissions": lambda w: w.update({"permissions": {"contents": "read"}}),
            "workflow-level secret": lambda w: w.update(
                {"env": {"T": "${{ secrets.TWO_BOT_STAGING_PLAN_DATABASE_URL }}"}}),
            "cancelling concurrency": lambda w: w["concurrency"].update({"cancel-in-progress": "true"}),
            "shared concurrency group": lambda w: w["concurrency"].update({"group": "staging-lifecycle"}),
            "second job": lambda w: w["jobs"].update({"again": deepcopy(job(w))}),
            "wrong environment": lambda w: job(w).update({"environment": "staging"}),
            "production environment": lambda w: job(w).update({"environment": "production"}),
            "no environment": lambda w: job(w).pop("environment"),
            "branch condition removed": lambda w: job(w).pop("if"),
            "any branch": lambda w: job(w).update({"if": "github.ref != ''"}),
            "write grant": lambda w: job(w).update({"permissions": {"contents": "write"}}),
            "shorter timeout": lambda w: job(w).update({"timeout-minutes": "5"}),
            "longer timeout": lambda w: job(w).update({"timeout-minutes": "60"}),
            "nonstandard runner": lambda w: job(w).update({"runs-on": "ubuntu-latest-16-cores"}),
            "legacy routing": lambda w: job(w).update(
                {"runs-on": LEGACY_ROUTED_RUNNER.format(job="check")}),
            "job-level secret": lambda w: job(w).update(
                {"env": {"T": "${{ secrets.TWO_BOT_STAGING_PLAN_DATABASE_URL }}"}}),
            "container": lambda w: job(w).update({"container": {"image": "postgres"}}),
            "step condition": lambda w: job(w)["steps"][1].update({"if": "always()"}),
            "continue on error": lambda w: job(w)["steps"][1].update({"continue-on-error": "true"}),
            "artifact upload": lambda w: job(w)["steps"].append(
                {"uses": "actions/upload-artifact@pinned"}),
            "persisted credentials": lambda w: job(w)["steps"][0]["with"].update(
                {"persist-credentials": "true"}),
            "different checkout action": lambda w: job(w)["steps"][0].update(
                {"uses": "actions/checkout@v7"}),
            "unshallow checkout": lambda w: job(w)["steps"][0]["with"].update({"fetch-depth": "0"}),
            "full worktree": lambda w: job(w)["steps"][0]["with"].pop("sparse-checkout"),
            "wider worktree": lambda w: job(w)["steps"][0]["with"].update({"sparse-checkout": "/scripts/"}),
            "cone checkout": lambda w: job(w)["steps"][0]["with"].update({"sparse-checkout-cone-mode": "true"}),
            "checkout filter override": lambda w: job(w)["steps"][0]["with"].update({"filter": "blob:none"}),
            "checkout ref override": lambda w: job(w)["steps"][0]["with"].update({"ref": "main"}),
            "extra secret": lambda w: job(w)["steps"][1]["env"].update(
                {"X": "${{ secrets.TWO_BOT_STAGING_MIGRATOR_DATABASE_URL }}"}),
            "dropped login secret": lambda w: job(w)["steps"][1]["env"].pop(
                "TWO_BOT_STAGING_PLAN_DATABASE_URL"),
            "dropped host pin": lambda w: job(w)["steps"][1]["env"].pop(
                "TWO_BOT_STAGING_HOST"),
            "blanket secrets": lambda w: job(w)["steps"][1]["env"].update({"ALL": "${{ toJSON(secrets) }}"}),
            "pin as input": lambda w: job(w)["steps"][1]["env"].update(
                {"TWO_BOT_STAGING_HOST": "${{ inputs.host }}"}),
            "inline expression": lambda w: job(w)["steps"][1].update(
                {"run": "set -o pipefail\npython3 scripts/staging_retention_census.py ${{ vars.X }}\n"}),
            "missing pipefail": lambda w: job(w)["steps"][1].update(
                {"run": "python3 scripts/staging_retention_census.py\n"}),
            "missing shell": lambda w: job(w)["steps"][1].pop("shell"),
            "shell trace": lambda w: job(w)["steps"][1].update({"run": "set -x\n" + CENSUS_COMMAND}),
            "other script": lambda w: job(w)["steps"][1].update(
                {"run": CENSUS_COMMAND.replace("staging_retention_census", "other")}),
            "wrangler action": lambda w: job(w)["steps"].insert(
                1, {"uses": "cloudflare/wrangler-action@pinned"}),
        }
        for label, change in changes.items():
            with self.subTest(change=label):
                self.assertTrue(mutate(change))
        # The inventory pin fails closed if the workflow disappears or gains a job.
        missing = deepcopy(workflows)
        del missing["staging-retention-census.yml"]
        self.assertTrue(workflow_policy_errors(missing))
        self.assertEqual(workflow_policy_errors(workflows), [])

    def test_staging_fixture_census_shape_is_pinned(self):
        workflows = self.workflows
        self.assertEqual(staging_fixture_census_errors(workflows["staging-fixture-census.yml"]), [])

        def mutate(change):
            copy = deepcopy(workflows["staging-fixture-census.yml"])
            change(copy)
            return staging_fixture_census_errors(copy)

        def job(copy):
            return copy["jobs"]["fixture-census"]

        changes = {
            "push trigger": lambda w: w["on"].update({"push": {"branches": ["main"]}}),
            "schedule trigger": lambda w: w["on"].update({"schedule": [{"cron": "0 * * * *"}]}),
            "dispatch input": lambda w: w["on"].update(
                {"workflow_dispatch": {"inputs": {"mode": {"type": "string"}}}}),
            "top-level permissions": lambda w: w.update({"permissions": {"contents": "read"}}),
            "workflow-level secret": lambda w: w.update(
                {"env": {"T": "${{ secrets.TWO_BOT_STAGING_PLAN_DATABASE_URL }}"}}),
            "cancelling concurrency": lambda w: w["concurrency"].update({"cancel-in-progress": "true"}),
            "shared concurrency group": lambda w: w["concurrency"].update({"group": "staging-lifecycle"}),
            "sibling concurrency group": lambda w: w["concurrency"].update({"group": "staging-retention-census"}),
            "second job": lambda w: w["jobs"].update({"again": deepcopy(job(w))}),
            "wrong environment": lambda w: job(w).update({"environment": "staging"}),
            "production environment": lambda w: job(w).update({"environment": "production"}),
            "no environment": lambda w: job(w).pop("environment"),
            "branch condition removed": lambda w: job(w).pop("if"),
            "any branch": lambda w: job(w).update({"if": "github.ref != ''"}),
            "write grant": lambda w: job(w).update({"permissions": {"contents": "write"}}),
            "shorter timeout": lambda w: job(w).update({"timeout-minutes": "5"}),
            "longer timeout": lambda w: job(w).update({"timeout-minutes": "60"}),
            "nonstandard runner": lambda w: job(w).update({"runs-on": "ubuntu-latest-16-cores"}),
            "legacy routing": lambda w: job(w).update(
                {"runs-on": LEGACY_ROUTED_RUNNER.format(job="check")}),
            "legacy sibling routing": lambda w: job(w).update(
                {"runs-on": LEGACY_ROUTED_RUNNER.format(job="census")}),
            "job-level secret": lambda w: job(w).update(
                {"env": {"T": "${{ secrets.TWO_BOT_STAGING_PLAN_DATABASE_URL }}"}}),
            "container": lambda w: job(w).update({"container": {"image": "postgres"}}),
            "step condition": lambda w: job(w)["steps"][1].update({"if": "always()"}),
            "continue on error": lambda w: job(w)["steps"][1].update({"continue-on-error": "true"}),
            "artifact upload": lambda w: job(w)["steps"].append(
                {"uses": "actions/upload-artifact@pinned"}),
            "persisted credentials": lambda w: job(w)["steps"][0]["with"].update(
                {"persist-credentials": "true"}),
            "extra secret": lambda w: job(w)["steps"][1]["env"].update(
                {"X": "${{ secrets.TWO_BOT_STAGING_MIGRATOR_DATABASE_URL }}"}),
            "dropped login secret": lambda w: job(w)["steps"][1]["env"].pop(
                "TWO_BOT_STAGING_PLAN_DATABASE_URL"),
            "dropped host pin": lambda w: job(w)["steps"][1]["env"].pop(
                "TWO_BOT_STAGING_HOST"),
            "blanket secrets": lambda w: job(w)["steps"][1]["env"].update({"ALL": "${{ toJSON(secrets) }}"}),
            "pin as input": lambda w: job(w)["steps"][1]["env"].update(
                {"TWO_BOT_STAGING_HOST": "${{ inputs.host }}"}),
            "inline expression": lambda w: job(w)["steps"][1].update(
                {"run": FIXTURE_CENSUS_COMMAND + "echo ${{ vars.X }}\n"}),
            "missing pipefail": lambda w: job(w)["steps"][1].update(
                {"run": "python3 scripts/staging_retention_census.py fixture-scope\n"}),
            "missing mode": lambda w: job(w)["steps"][1].update(
                {"run": CENSUS_COMMAND}),
            "missing shell": lambda w: job(w)["steps"][1].pop("shell"),
            "shell trace": lambda w: job(w)["steps"][1].update({"run": "set -x\n" + FIXTURE_CENSUS_COMMAND}),
            "other script": lambda w: job(w)["steps"][1].update(
                {"run": FIXTURE_CENSUS_COMMAND.replace("staging_retention_census", "other")}),
            "full worktree": lambda w: job(w)["steps"][0]["with"].pop("sparse-checkout"),
            "extra checkout path": lambda w: job(w)["steps"][0]["with"].update(
                {"sparse-checkout": "/scripts/staging_retention_census.py\n/README.md"}),
            "cone checkout": lambda w: job(w)["steps"][0]["with"].update(
                {"sparse-checkout-cone-mode": "true"}),
            "checkout ref override": lambda w: job(w)["steps"][0]["with"].update({"ref": "main"}),
            "wrangler action": lambda w: job(w)["steps"].insert(
                1, {"uses": "cloudflare/wrangler-action@pinned"}),
        }
        for label, change in changes.items():
            with self.subTest(change=label):
                self.assertTrue(mutate(change))
        # The inventory pin fails closed if the workflow disappears or gains a job.
        missing = deepcopy(workflows)
        del missing["staging-fixture-census.yml"]
        self.assertTrue(workflow_policy_errors(missing))
        self.assertEqual(workflow_policy_errors(workflows), [])

    def test_staging_inventory_sparse_checkout_is_pinned(self):
        workflow = self.workflows["staging-ownership-status.yml"]
        checkout = workflow["jobs"]["inventory"]["steps"][0]["with"]
        self.assertEqual(checkout.get("sparse-checkout-cone-mode"), "false")
        patterns = checkout["sparse-checkout"]
        dependency = "/scripts/build_identity.py\n"
        self.assertIn(dependency, patterns)
        self.assertEqual(staging_ownership_status_errors(workflow), [])

        for label, replacement in (
            ("full tree", {}),
            ("cone mode", {"sparse-checkout": patterns, "sparse-checkout-cone-mode": "true"}),
            ("extra path", {"sparse-checkout": patterns + "/wrangler/\n", "sparse-checkout-cone-mode": "false"}),
            ("missing transitive import", {"sparse-checkout": patterns.replace(dependency, ""),
                                           "sparse-checkout-cone-mode": "false"}),
        ):
            with self.subTest(change=label):
                mutant = deepcopy(workflow)
                mutant_checkout = mutant["jobs"]["inventory"]["steps"][0]["with"]
                mutant_checkout.pop("sparse-checkout")
                mutant_checkout.pop("sparse-checkout-cone-mode")
                mutant_checkout.update(replacement)
                self.assertTrue(staging_ownership_status_errors(mutant))

    def test_slow_burn_tracker_reads_staging_bearer_and_isolates_fixtures(self):
        workflows = self.workflows
        tracker = workflows["slow-burn-tracker.yml"]
        live = tracker["jobs"]["tracker"]
        # Live runs read the existing `staging` Environment bearer; the
        # deployment: false form keeps the five-minute scrape out of the
        # staging deployment history.
        self.assertEqual(live.get("environment"), {"name": "staging", "deployment": "false"})
        self.assertEqual(live["steps"][3]["env"]["METRICS_SCRAPE_TOKEN"],
                         "${{ secrets.STAGING_METRICS_SCRAPE_TOKEN }}")
        # Fixture proofs run in their own job: no Environment, only the job token.
        self.assertIn("fixture", tracker["jobs"])
        fixture = tracker["jobs"]["fixture"]
        self.assertNotIn("environment", fixture)
        self.assertEqual(set(re.findall(r"secrets\.(\w+)", str(fixture))), {"GITHUB_TOKEN"})
        self.assertEqual(slow_burn_tracker_errors(tracker), [])

        def mutate(change):
            copy = deepcopy(tracker)
            change(copy)
            return slow_burn_tracker_errors(copy)

        def live_job(copy):
            return copy["jobs"]["tracker"]

        def fixture_job(copy):
            return copy["jobs"]["fixture"]

        def live_run(copy, text):
            live_job(copy)["steps"][3]["run"] = text(live_job(copy)["steps"][3]["run"])

        def fixture_run(copy, text):
            fixture_job(copy)["steps"][1]["run"] = text(fixture_job(copy)["steps"][1]["run"])

        bearer = "${{ secrets.STAGING_METRICS_SCRAPE_TOKEN }}"
        staging = {"name": "staging", "deployment": "false"}
        changes = {
            "pull_request trigger": lambda w: w["on"].update({"pull_request": None}),
            "pull_request_target trigger": lambda w: w["on"].update({"pull_request_target": None}),
            "workflow_run trigger": lambda w: w["on"].update({"workflow_run": {"workflows": ["check"]}}),
            "workflow-level secret": lambda w: w.update({"env": {"T": bearer}}),
            "workflow-level shell default": lambda w: w.update(
                {"defaults": {"run": {"shell": "echo {0}"}}}),
            "live job shell default": lambda w: live_job(w).update(
                {"defaults": {"run": {"shell": "echo {0}"}}}),
            "fixture job shell default": lambda w: fixture_job(w).update(
                {"defaults": {"run": {"shell": "echo {0}"}}}),
            "live run step shell override": lambda w: live_job(w)["steps"][3].update(
                {"shell": "echo {0}"}),
            "fixture run step shell override": lambda w: fixture_job(w)["steps"][1].update(
                {"shell": "echo {0}"}),
            "third job": lambda w: w["jobs"].update({"again": deepcopy(live_job(w))}),
            "fixture job dropped": lambda w: w["jobs"].pop("fixture"),
            # Live job: exactly the existing staging bearer, from main only.
            "old tracker environment": lambda w: live_job(w).update({"environment": "slow-burn-tracker"}),
            "deployment-creating staging": lambda w: live_job(w).update({"environment": "staging"}),
            "deployment true": lambda w: live_job(w).update(
                {"environment": {"name": "staging", "deployment": "true"}}),
            "production environment": lambda w: live_job(w).update(
                {"environment": {"name": "production", "deployment": "false"}}),
            "no live environment": lambda w: live_job(w).pop("environment"),
            "unbound secret name": lambda w: live_job(w)["steps"][3]["env"].update(
                {"METRICS_SCRAPE_TOKEN": "${{ secrets.METRICS_SCRAPE_TOKEN }}"}),
            "production bearer": lambda w: live_job(w)["steps"][3]["env"].update(
                {"METRICS_SCRAPE_TOKEN": "${{ secrets.PRODUCTION_METRICS_SCRAPE_TOKEN }}"}),
            "dropped bearer": lambda w: live_job(w)["steps"][3]["env"].pop("METRICS_SCRAPE_TOKEN"),
            # The script reads METRICS_SCRAPE_TOKEN: the bearer must keep that name.
            "bearer under another name": lambda w: live_job(w)["steps"][3]["env"].update(
                {"SCRAPE_TOKEN": live_job(w)["steps"][3]["env"].pop("METRICS_SCRAPE_TOKEN")}),
            "dropped worker url": lambda w: live_job(w)["steps"][3]["env"].pop("STAGING_WORKER_URL"),
            "bearer on the job": lambda w: live_job(w).update({"env": {"METRICS_SCRAPE_TOKEN": bearer}}),
            "bearer on the restore": lambda w: live_job(w)["steps"][1].update(
                {"env": {"METRICS_SCRAPE_TOKEN": bearer}}),
            "extra staging secret": lambda w: live_job(w)["steps"][3]["env"].update(
                {"X": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}),
            "blanket secrets": lambda w: live_job(w)["steps"][3]["env"].update(
                {"ALL": "${{ toJSON(secrets) }}"}),
            "live any branch": lambda w: live_job(w).update(
                {"if": "(github.event.inputs.fixture || 'live') == 'live'"}),
            "live runs fixtures": lambda w: live_job(w).update({"if": "github.ref == 'refs/heads/main'"}),
            "live passes a fixture": lambda w: live_run(w, lambda run: run.replace(
                "args=(", "args=(--fixture fire ")),
            # argparse is last-wins: an appended flag overrides the pinned one.
            "live forced dry run": lambda w: live_run(w, lambda run: run.replace(
                '"${args[@]}"', '"${args[@]}" --dry-run')),
            "live inline input": lambda w: live_run(w, lambda run: run + 'echo "${{ github.event.inputs.dry_run }}"\n'),
            "live shell trace": lambda w: live_run(w, lambda run: "set -x\n" + run),
            "live write grant": lambda w: live_job(w).update(
                {"permissions": {"contents": "write", "issues": "write"}}),
            "live persisted credentials": lambda w: live_job(w)["steps"][0]["with"].update(
                {"persist-credentials": "true"}),
            "live checkout ref swap": lambda w: live_job(w)["steps"][0]["with"].update(
                {"ref": "evil-branch"}),
            "live checkout repository swap": lambda w: live_job(w)["steps"][0]["with"].update(
                {"repository": "evil/repo"}),
            "live save only on success": lambda w: live_job(w)["steps"][4].update({"if": "success()"}),
            "idle scrape allowed": lambda w: live_job(w)["steps"][3].pop("if"),
            "idle cache refreshed": lambda w: live_job(w)["steps"][4].update({"if": "${{ !cancelled() }}"}),
            "observer acquires": lambda w: live_job(w)["steps"][2].update(
                {"run": SLOW_BURN_OBSERVER_STEP["run"].replace(" observe", " acquire")}),
            "observer tolerates refusal": lambda w: live_job(w)["steps"][2].update({"continue-on-error": "true"}),
            "observer gated off": lambda w: live_job(w)["steps"][2].update({"if": "false"}),
            "observer missing scrape preflight": lambda w: live_job(w)["steps"][2]["env"].pop("METRICS_CONFIGURED"),
            "observer secret leaked to scrape": lambda w: live_job(w)["steps"][3]["env"].update(
                {"OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}),
            "idle receipt dropped": lambda w: live_job(w)["steps"][5]["with"].update(
                {"path": "slow-burn-tracker-evidence.json\nslow-burn-exposition.prom\n"}),
            # Fixture job: proof runs never reach the staging Environment.
            "fixture binds staging": lambda w: fixture_job(w).update({"environment": deepcopy(staging)}),
            "fixture binds deployment staging": lambda w: fixture_job(w).update({"environment": "staging"}),
            "fixture binds tracker environment": lambda w: fixture_job(w).update(
                {"environment": "slow-burn-tracker"}),
            "fixture reads the bearer": lambda w: fixture_job(w)["steps"][1]["env"].update(
                {"METRICS_SCRAPE_TOKEN": bearer}),
            "fixture reads the old secret": lambda w: fixture_job(w)["steps"][1]["env"].update(
                {"METRICS_SCRAPE_TOKEN": "${{ secrets.METRICS_SCRAPE_TOKEN }}"}),
            "fixture reads the staging url": lambda w: fixture_job(w)["steps"][1]["env"].update(
                {"STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}"}),
            "fixture blanket secrets": lambda w: fixture_job(w)["steps"][1]["env"].update(
                {"ALL": "${{ toJSON(secrets) }}"}),
            "fixture job-level secret": lambda w: fixture_job(w).update({"env": {"T": bearer}}),
            "fixture runs live": lambda w: fixture_job(w).update({"if": "github.ref == 'refs/heads/main'"}),
            "fixture any branch": lambda w: fixture_job(w).update(
                {"if": "github.event_name == 'workflow_dispatch' && (github.event.inputs.fixture == 'fire'"
                       " || github.event.inputs.fixture == 'clear')"}),
            "fixture drops the flag": lambda w: fixture_run(w, lambda run: run.replace(
                '--fixture "$TRACKER_FIXTURE" ', "")),
            "fixture live label": lambda w: fixture_run(w, lambda run: run.replace(
                "--label slow-burn-test ", "")),
            "fixture label override": lambda w: fixture_run(w, lambda run: run.replace(
                '"${args[@]}"', '"${args[@]}" --label slow-burn')),
            "fixture title override": lambda w: fixture_run(w, lambda run: run.replace(
                '"${args[@]}"', "\"${args[@]}\" --title-prefix '[voice-join-slow-burn]'")),
            "fixture inline input": lambda w: fixture_run(w, lambda run: run.replace(
                '"$TRACKER_FIXTURE"', '"${{ github.event.inputs.fixture }}"')),
            "fixture restores the ring": lambda w: fixture_job(w)["steps"].insert(
                1, deepcopy(live_job(w)["steps"][1])),
            "fixture saves the ring": lambda w: fixture_job(w)["steps"].insert(
                2, deepcopy(live_job(w)["steps"][4])),
            "fixture write grant": lambda w: fixture_job(w).update(
                {"permissions": {"contents": "write", "issues": "write"}}),
            "fixture persisted credentials": lambda w: fixture_job(w)["steps"][0]["with"].update(
                {"persist-credentials": "true"}),
            "fixture checkout ref swap": lambda w: fixture_job(w)["steps"][0]["with"].update(
                {"ref": "evil-branch"}),
            "fixture checkout repository swap": lambda w: fixture_job(w)["steps"][0]["with"].update(
                {"repository": "evil/repo"}),
            "fixture nonstandard runner": lambda w: fixture_job(w).update({"runs-on": "ubuntu-latest-16-cores"}),
            "fixture on tracker routing": lambda w: fixture_job(w).update(
                {"runs-on": LEGACY_ROUTED_RUNNER.format(job="tracker")}),
        }
        for job_id in ("tracker", "fixture"):
            with self.subTest(job=job_id, change="redundant node setup"):
                self.assertTrue(mutate(lambda w: w["jobs"][job_id]["steps"].insert(1, {
                    "uses": "actions/setup-node@" + "a" * 40, "with": {"node-version": "24"},
                })))
        for label, change in changes.items():
            with self.subTest(change=label):
                self.assertTrue(mutate(change))
        # The inventory pin fails closed if the workflow disappears or gains a job.
        missing = deepcopy(workflows)
        del missing["slow-burn-tracker.yml"]
        self.assertTrue(workflow_policy_errors(missing))
        self.assertEqual(workflow_policy_errors(workflows), [])

    def test_synthetic_missing_binding_notices_cannot_hide_failure(self):
        mutations = {
            "dead branch": lambda run: run.replace(
                "exit 1", "if false; then\nexit 1\nfi"),
            "early success": lambda run: run.replace("exit 1", "exit 0\nexit 1"),
            "uncalled function": lambda run: run.replace(
                "exit 1", "unused() {\nexit 1\n}"),
            "heredoc": lambda run: run.replace(
                "exit 1", "cat <<'EOF'\nexit 1\nEOF"),
        }
        for job_id in ("staging", "prod-passive"):
            original = next(step for step in self.workflows["synthetic-user-flow.yml"]["jobs"][job_id]["steps"]
                            if step.get("name", "").startswith("Fail closed when the "))
            baseline = subprocess.run(
                ["bash", "--noprofile", "--norc", "-c", original["run"]],
                env={"PATH": os.defpath}, capture_output=True, text=True, timeout=5)
            self.assertEqual(baseline.returncode, 1)
            self.assertIn("::error::", baseline.stdout)
            for label, transform in mutations.items():
                with self.subTest(job=job_id, mutation=label):
                    changed = deepcopy(self.workflows)
                    notice = next(step for step in changed["synthetic-user-flow.yml"]["jobs"][job_id]["steps"]
                                  if step.get("name", "").startswith("Fail closed when the "))
                    notice["run"] = transform(notice["run"])
                    result = subprocess.run(
                        ["bash", "--noprofile", "--norc", "-c", notice["run"]],
                        env={"PATH": os.defpath}, capture_output=True, text=True, timeout=5)
                    self.assertEqual(result.returncode, 0)
                    self.assertTrue(scheduled_binding_audit_errors(changed), label)
                    self.assertTrue(synthetic_user_flow_errors(changed["synthetic-user-flow.yml"]), label)
                    self.assertTrue(workflow_policy_errors(changed), label)
            for scope in ("step", "job", "workflow"):
                with self.subTest(job=job_id, mutation="shell override", scope=scope):
                    changed = deepcopy(self.workflows)
                    workflow = changed["synthetic-user-flow.yml"]
                    job = workflow["jobs"][job_id]
                    if scope == "step":
                        next(step for step in job["steps"]
                             if step.get("name", "").startswith("Fail closed when the "))["shell"] = "echo {0}"
                    else:
                        holder = job if scope == "job" else workflow
                        holder["defaults"] = {"run": {"shell": "echo {0}"}}
                    self.assertTrue(scheduled_binding_audit_errors(changed))
                    self.assertTrue(synthetic_user_flow_errors(workflow))
                    self.assertTrue(workflow_policy_errors(changed))

    NATIVE_RUST_INSTALLER_RUN = "bash .github/scripts/install-rust-toolchain.sh"
    NATIVE_RUST_WORKFLOWS = ("check.yml", "reusable-rust-nextest.yml")

    def rust_installer(self, workflow_name, step):
        """Return {"toolchain", "components"} for an installer step, else None.

        Migrated workflows must use the native installer (bash step, pin and
        components in env); a leftover action step fails rather than being
        skipped by the enumeration.
        """
        is_action = str(step.get("uses", "")).startswith("dtolnay/rust-toolchain@")
        if workflow_name in self.NATIVE_RUST_WORKFLOWS:
            self.assertFalse(is_action, "dtolnay/rust-toolchain action must not return")
            if str(step.get("run", "")).strip() != self.NATIVE_RUST_INSTALLER_RUN:
                return None
            self.assertEqual(step.get("shell"), "bash", "native installer must run under bash")
            self.assertIsInstance(step.get("env", {}).get("RUST_TOOLCHAIN"), str)
            self.assertIsInstance(step["env"].get("RUST_COMPONENTS"), str)
            self.assertNotIn("with", step)
            return {"toolchain": step["env"]["RUST_TOOLCHAIN"],
                    "components": step["env"]["RUST_COMPONENTS"]}
        if not is_action:
            return None
        with_ = step.get("with") or {}
        return {"toolchain": with_.get("toolchain"), "components": with_.get("components", "")}

    def pinned_toolchain_lanes(self, channel):
        # Every PR-gating job that installs the repository pin: all of
        # check.yml and the shared nextest lane it
        # calls. The nightly-pinned fuzz lane installs a different toolchain
        # and is excluded by the channel match.
        lanes = []
        for workflow_name in ("check.yml", "reusable-rust-nextest.yml"):
            for job_id, job in self.workflows[workflow_name]["jobs"].items():
                if any((installer := self.rust_installer(workflow_name, step)) is not None
                       and installer["toolchain"] == channel
                       for step in job.get("steps", [])):
                    lanes.append((workflow_name, job_id))
        # Sentinels: an enumeration that silently found nothing would pass
        # every subtest vacuously.
        for lane in (("check.yml", "ignored-db-runtime"), ("reusable-rust-nextest.yml", "nextest")):
            self.assertIn(lane, lanes)
        self.assertNotIn(("check.yml", "fuzz-compile"), lanes)
        return lanes

    def early_pinned_components_retry(self):
        # This run-step installer is not a dtolnay action. Require exactly one
        # so removing it (or changing its id) cannot make the guard vacuous.
        steps = self.workflows["check.yml"]["jobs"]["check"]["steps"]
        installers = [index for index, step in enumerate(steps)
                      if step.get("id") == "pinned_components"]
        self.assertEqual(len(installers), 1, "check must install pinned_components before pip")
        index = installers[0]
        installer = steps[index]
        self.assertNotIn("uses", installer)
        self.assertEqual(installer.get("run", "").strip(),
                         "rustup toolchain install --no-self-update")
        # UniqueKeyLoader is a BaseLoader: even 'false' is a truthy string.
        self.assertEqual(installer.get("continue-on-error"), "true")
        self.assertLess(index + 1, len(steps), "the early installer needs an immediate retry")
        retry = steps[index + 1]
        self.assertNotIn("uses", retry)
        self.assertTrue(retry.get("run"), "the immediate retry must execute a script")
        self.assertEqual(retry.get("if"), "steps.pinned_components.outcome == 'failure'")
        self.assertEqual(retry.get("shell"), "bash")
        self.assertEqual(retry.get("env", {}).get("RUSTUP_PERMIT_COPY_RENAME"), "1")
        self.assertNotIn("continue-on-error", retry, "the early retry must not swallow failure")
        pip_steps = [index for index, step in enumerate(steps)
                     if "python3 -m pip" in step.get("run", "")]
        self.assertTrue(pip_steps, "check must retain its Python tooling install")
        self.assertLess(index + 1, min(pip_steps), "finish the toolchain before pip probes rustc")
        return retry

    def test_shared_boat_selector_rejects_weakened_and_out_of_scope_routes(self):
        weakened_fork_guard = RUST_TESTS_RUNNER.replace(
            "github.event.pull_request.head.repo.full_name == github.repository", "true"
        )
        weakened_actor_guard = RUST_TESTS_RUNNER.replace(
            "github.triggering_actor == 'Rick7C2'", "true"
        )
        for workflow, job_id, runs_on in (
            ("check.yml", "rust-tests", weakened_fork_guard),
            ("check.yml", "rust-tests", weakened_actor_guard),
            ("check.yml", "rust-tests", IGNORED_DB_RUNTIME_RUNNER),
            ("check.yml", "ignored-db-runtime", RUST_TESTS_RUNNER),
            ("check.yml", "coverage-plan", RUST_TESTS_RUNNER),
            ("nightly.yml", "rust-tests", RUST_TESTS_RUNNER),
        ):
            with self.subTest(workflow=workflow, job=job_id):
                self.assertNotEqual(runs_on, expected_runner(workflow, job_id))

    def assert_runner_cases(self, expression, defaults, cases):
        expression = expression.removeprefix("${{").removesuffix("}}").strip()
        for name, overrides, expected in cases:
            with self.subTest(case=name):
                context = {
                    "github.repository": "TogetherWeOwn/two-bot-next",
                    "github.event.repository.private": False,
                    "github.run_attempt": "1",
                    "github.actor": "Rick7C2",
                    "github.triggering_actor": "Rick7C2",
                    "github.base_ref": "",
                    "github.event.pull_request.base.ref": "",
                    "github.ref": "refs/heads/main",
                    "github.ref_protected": True,
                    "vars.CI_HEAVY_RUNNER": "",
                    **defaults, **overrides,
                }
                # Apply GitHub's case-insensitive comparisons without changing
                # the spelling of the label returned from the variable.
                text = re.sub(r"toJSON\((github\.[\w.]+)\)",
                              lambda match: repr(json.dumps(context[match[1]])), expression)
                text = re.sub(r"\b(?:github|vars|inputs)\.[\w.]+",
                              lambda match: repr(context[match[0]]), text)
                tree = ast.parse(text.replace("&&", " and ").replace("||", " or "), mode="eval")
                allowed = (ast.Expression, ast.BoolOp, ast.And, ast.Or, ast.Compare,
                           ast.Eq, ast.NotEq, ast.Constant)
                self.assertTrue(all(isinstance(node, allowed) for node in ast.walk(tree)))
                for comparison in (node for node in ast.walk(tree) if isinstance(node, ast.Compare)):
                    for operand in (comparison.left, *comparison.comparators):
                        self.assertIsInstance(operand, ast.Constant)
                        self.assertIsInstance(operand.value, str)
                        operand.value = operand.value.casefold()
                result = eval(compile(tree, "<runner selection>", "eval"), {"__builtins__": {}})
                self.assertEqual(result, expected)

    def test_duplicate_keys_cannot_hide_an_enabled_job(self):
        with self.assertRaises(ValueError):
            yaml.load("jobs:\n  deploy:\n    if: '${{ false }}'\n    if: true\n", Loader=UniqueKeyLoader)

    def test_nextest_ci_profile_disables_fail_fast(self):
        # Fail-fast cancels not-yet-started tests after the first exhausted
        # failure, so junit.xml omits them and per-run ledger rows stop
        # being comparable. The evidence lane must run everything.
        import tomllib
        config = tomllib.loads((ROOT / ".config/nextest.toml").read_text(encoding="utf-8"))
        profile = config["profile"]["ci"]
        # The lane only runs weekly now, so pin the JUnit path it copies.
        self.assertEqual(profile["junit"]["path"], "junit.xml")
        self.assertEqual(profile.get("retries"), 1)
        self.assertIs(profile.get("fail-fast"), False)

    def test_ci_speed_rollout_documents_pr_local_cache(self):
        rollout = (ROOT / "docs/ci-speed-rollout.md").read_text(encoding="utf-8")
        # Markdown wraps mid-phrase, so match on whitespace-normalized text.
        flat = " ".join(rollout.split())
        self.assertIn("local disk", flat)
        self.assertNotIn("adds no cache footprint", flat)

    def test_every_job_declares_a_timeout(self):
        # Direct jobs state a ceiling instead of burning the six-hour default.
        # Reusable callers cannot declare timeout-minutes: execution ceilings
        # belong to the callee jobs. Local callees are also in self.workflows;
        # pinned organization callees own their ceilings in their source repo.
        # Numeric ceilings stay at or below 360; expressions (the push-dependent
        # lanes) only need to be present and non-blank.
        for name, workflow in self.workflows.items():
            for job_id, job in workflow["jobs"].items():
                with self.subTest(workflow=name, job=job_id):
                    if "uses" in job:
                        self.assertNotIn("timeout-minutes", job)
                        continue
                    self.assertIn("timeout-minutes", job)
                    ceiling = job["timeout-minutes"]
                    self.assertIsNotNone(ceiling)
                    self.assertTrue(str(ceiling).strip())
                    if re.fullmatch(r"\d+", str(ceiling)):
                        self.assertGreaterEqual(int(ceiling), 1)
                        self.assertLessEqual(int(ceiling), 360)

    def test_base_attestation_only_executes_verified_base(self):
        self.assertNotIn("base-attestation.yml", self.workflows)
        self.assertNotIn("base-attestation.yaml", self.workflows)
        fixture = ROOT / "scripts/ci/fixtures/base-attestation.yml"
        workflow = yaml.load(fixture.read_text(), Loader=UniqueKeyLoader)
        self.assertEqual(set(workflow), {"name", "on", "permissions", "jobs"})
        self.assertEqual(set(workflow["jobs"]), {"metadata"})
        self.assertEqual(workflow["on"], {"pull_request_target": {"types": [
            "opened", "edited", "synchronize", "reopened", "ready_for_review"]}})
        self.assertNotIn("concurrency", workflow)
        job = workflow["jobs"]["metadata"]
        self.assertEqual(set(job), {"name", "permissions", "runs-on", "timeout-minutes", "steps"})
        self.assertEqual(job["permissions"], {"contents": "read", "pull-requests": "read"})
        self.assertEqual(job["runs-on"], "ubuntu-latest")
        self.assertEqual(job["timeout-minutes"], "5")
        checkout, execute = job["steps"]
        self.assertEqual(checkout["uses"], "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1")
        self.assertEqual(checkout["with"], {
            "ref": "${{ github.sha }}", "persist-credentials": "false",
            "sparse-checkout": ".github/scripts\nscripts/script_intake.py\n",
            "sparse-checkout-cone-mode": "false"})
        self.assertEqual(execute["shell"], "python3 -I {0}")
        self.assertEqual(execute["env"], {"GH_TOKEN": "${{ github.token }}"})
        self.assertEqual(set(execute), {"name", "env", "shell", "run"})
        script = compile(execute["run"], "workflow", "exec")
        environment = {"GITHUB_SHA": "a" * 40, "GITHUB_WORKSPACE": "/synthetic",
                       "GITHUB_EVENT_PATH": "/synthetic-event"}
        for actual, allowed in (("a" * 40, True), ("b" * 40, False)):
            with self.subTest(allowed=allowed), patch.dict(os.environ, environment, clear=True), \
                    patch("subprocess.check_output", return_value=actual + "\n"), \
                    patch("runpy.run_path") as run, patch.object(sys, "path", list(sys.path)), \
                    patch.object(sys, "argv", list(sys.argv)):
                if allowed:
                    exec(script, {})
                    run.assert_called_once_with("/synthetic/.github/scripts/base_attestation_gate.py",
                                                run_name="__main__")
                    self.assertEqual(sys.argv[1:], ["--event", "/synthetic-event"])
                else:
                    with self.assertRaises(SystemExit):
                        exec(script, {})
                    run.assert_not_called()

if __name__ == "__main__":
    unittest.main()
